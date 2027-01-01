use syntax::TextRange;
use test_fixture::{fixture, fixture_with_level, Fixture};

use crate::{
    hierarchy, highlight, hover, navigation,
    references::{self, AccessKind, UsageKind},
    signature_help, structure, FilePosition, HlTag, NavFile, SymbolKind,
};

fn position(fx: &Fixture) -> FilePosition {
    let (_, file_id, offset) = fx.position();
    FilePosition { file_id, offset }
}

/// 第一个包含 `needle` 的文件里的位置。
fn position_at(fx: &Fixture, needle: &str) -> FilePosition {
    for file in &fx.files {
        let text: &str = file.source.text(&fx.db);
        if let Some(idx) = text.find(needle) {
            return FilePosition {
                file_id: file.file_id,
                offset: syntax::TextSize::from(idx as u32),
            };
        }
    }
    panic!("fixture 里没有 `{needle}`");
}

/// 引用所在行的文本（去掉缩进）。
fn reference_lines(fx: &Fixture, needle: &str, include_declaration: bool) -> Vec<String> {
    let refs = references::find_all_refs(
        &fx.db,
        crate::WindowScope::All,
        position_at(fx, needle),
        include_declaration,
    )
    .unwrap();
    let file = fx.file();
    let text: &str = file.source.text(&fx.db);
    refs.iter()
        .map(|r| {
            let start = usize::from(r.range.start());
            let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
            let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
            text[line_start..line_end].trim().to_owned()
        })
        .collect()
}

/// 跳转到实现的目标（名字）。
fn implementation_names(fx: &Fixture, needle: &str) -> Vec<String> {
    navigation::goto_implementation(&fx.db, crate::WindowScope::All, position_at(fx, needle))
        .map(|result| {
            result
                .info
                .iter()
                .map(|nav| slice(fx, &nav.file, nav.focus_range).to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn slice<'a>(fx: &'a Fixture, file: &NavFile, range: TextRange) -> &'a str {
    let NavFile::Source(file_id) = file else {
        panic!("目标不在源码里")
    };
    let source = base_db::source_file(&fx.db, *file_id).unwrap();
    let text: &str = source.text(&fx.db);
    &text[usize::from(range.start())..usize::from(range.end())]
}

/// 引用（不含声明）的（文本，访问方式，用法种类），按 `find_all_refs` 返回的顺序。
fn classified(
    fx: &Fixture,
    refs: &[references::ReferenceItem],
) -> Vec<(String, references::AccessKind, references::UsageKind)> {
    refs.iter()
        .filter(|r| !r.is_declaration)
        .map(|r| {
            let source = base_db::source_file(&fx.db, r.file_id).unwrap();
            let text =
                &source.text(&fx.db)[usize::from(r.range.start())..usize::from(r.range.end())];
            (text.to_owned(), r.access, r.kind)
        })
        .collect()
}

#[test]
fn goto_definition_of_local_field_and_method() {
    let fx = fixture(
        r#"
class Main {
    int count;
    int next() { return count + 1; }
    void f() {
        int local = ne$0xt();
    }
}
"#,
    );
    let result =
        navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    let nav = &result.info[0];
    assert_eq!(nav.kind, SymbolKind::Method);
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "next");
    assert!(slice(&fx, &nav.file, nav.full_range).starts_with("int next()"));
}

#[test]
fn goto_definition_across_files() {
    let fx = fixture(
        r#"
//- /a/Foo.java
package a;
public class Foo { public void bar() {} }
//- /b/Main.java
package b;
import a.Foo;
class Main {
    void f(Foo foo) { foo.ba$0r(); }
}
"#,
    );
    let result =
        navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    let nav = &result.info[0];
    assert_eq!(
        nav.file,
        NavFile::Source(fx.file_by_path("/a/Foo.java").file_id)
    );
    assert_eq!(nav.container.as_deref(), Some("a.Foo"));
}

#[test]
fn goto_type_definition_of_variable() {
    let fx = fixture(
        r#"
class Foo {}
class Main {
    void f() {
        Foo foo = new Foo();
        fo$0o.toString();
    }
}
"#,
    );
    let result = navigation::goto_type_definition(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info[0].name, "Foo");
    assert_eq!(result.info[0].kind, SymbolKind::Class);
}

#[test]
fn goto_implementation_of_interface_method() {
    let fx = fixture(
        r#"
interface Shape { double ar$0ea(); }
class Circle implements Shape { public double area() { return 1; } }
class Square implements Shape { public double area() { return 2; } }
"#,
    );
    let result =
        navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    let mut containers: Vec<_> = result
        .info
        .iter()
        .filter_map(|nav| nav.container.clone())
        .collect();
    containers.sort();
    assert_eq!(containers, ["Circle", "Square"]);
}

/// 菱形匿名类也是实现，从索引里找得到；只有可能写了 `outer.new Inner<>() {…}` 的文件才解析
/// （有 Unicode 转义的文件按文本说不准）。
#[test]
fn goto_implementation_finds_diamond_bodies_without_parsing() {
    let fx = fixture(
        r#"
//- /p/Job.java
package p;
public interface Job<T> { void r$0un(T value); }
//- /p/Uses.java
package p;
class Uses {
    static <T> Job<T> wrap(Job<T> job, String name) { return job; }
    static class Base<T> implements Job<T> {
        Base(Object... args) {}
        public void run(T value) {}
    }
    Job<String> nested = wrap(new Base<>(")", new Base<>() { public void run(Object value) {} }) {
        public void run(String value) {}
    }, "<>");
    Job<String> lines = new Job<>(
        /* ) */
    )
    // {
    {
        public void run(String value) {}
    };
}
//- /p/Unfinished.java
package p;
class Unfinished { void f() { register(new Job<>( { public void run(String value) {} }); } }
//- /p/Escaped.java
package p;
class Escaped { Job<String> job = new Job<>() // \u000a {
    public void run(String value) {} }; }
//- /p/Lists.java
package p;
class Lists { java.util.List<String> run = new java.util.ArrayList<>(); }
"#,
    );
    let (result, executions) = ide_db::record_executions(&fx.db, || {
        navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx)).unwrap()
    });
    assert_eq!(result.info.len(), 6, "{:?}", result.info);
    assert_eq!(
        executions.count("diamond_anonymous_classes"),
        1,
        "{executions:?}"
    );
}

#[test]
fn goto_implementation_of_inherited_default_method() {
    let fx = fixture(
        r#"
interface Service<T> { default String name() { return "service"; } }
class UserService implements Service<String> {}
class Caller { String run(Service<String> svc) { return svc.na$0me(); } }
"#,
    );
    let result =
        navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    let nav = &result.info[0];
    assert_eq!(nav.container.as_deref(), Some("Service"));
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "name");
}

#[test]
fn goto_implementation_of_overridden_default_method() {
    let fx = fixture(
        r#"
interface Service<T> { default String name() { return "service"; } }
class UserService implements Service<String> {}
class OtherService implements Service<String> { public String name() { return "other"; } }
class Caller { String run(Service<String> svc) { return svc.na$0me(); } }
"#,
    );
    let result =
        navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    assert_eq!(result.info[0].container.as_deref(), Some("OtherService"));
}

#[test]
fn goto_implementation_of_methods_that_cannot_be_overridden() {
    for (source, expected) in [
        ("class A { final void f$0() {} }\nclass B extends A {}\n", 0),
        (
            "class A { static void f$0() {} }\nclass B extends A { static void f() {} }\n",
            0,
        ),
        ("final class A { void f$0() {} }\n", 0),
        (
            "class A { void f$0() {} }\nclass B extends A { void f() {} }\n",
            1,
        ),
    ] {
        let fx = fixture(source);
        let result =
            navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx))
                .unwrap();
        assert_eq!(result.info.len(), expected, "{source}");
    }
}

/// 只有数组元素类型不同的重载不是同一条覆写链（#154）。
const ARRAY_OVERLOADS: &str = r#"
class Arr {
    void take(int[] a) {}
    void take(String[] a) {}
    void opts(Integer... a) {}
    void opts(String... a) {}
    void use(Sub s) {
        take(new int[0]);
        take(new String[0]);
        opts(1, 2);
        opts("a", "b");
        s.take(new long[0]);
    }
}
class Sub extends Arr {
    void take(long[] a) {}
}
"#;

#[test]
fn erased_overloads_keep_the_override_and_the_overload() {
    let fx = fixture(
        r#"
class Box<T> {}
class Parent { void accept(Box<String> box) {} }
class Child extends Parent {
    @Override void accept(Box box) {}
    void accept(int n) {}
    void run(Box<String> value) {
        accept(value);
        accept(1);
    }
}
"#,
    );
    assert_eq!(reference_lines(&fx, "accept(int n)", false), ["accept(1);"]);
    assert_eq!(
        reference_lines(&fx, "accept(Box box)", false),
        ["accept(value);"]
    );
}

#[test]
fn references_separate_array_element_overloads() {
    let fx = fixture(ARRAY_OVERLOADS);
    assert_eq!(
        reference_lines(&fx, "take(int[] a)", false),
        vec!["take(new int[0]);".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "take(String[] a)", false),
        vec!["take(new String[0]);".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "opts(Integer... a)", false),
        vec!["opts(1, 2);".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "opts(String... a)", false),
        vec!["opts(\"a\", \"b\");".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "take(long[] a)", false),
        vec!["s.take(new long[0]);".to_owned()]
    );
}

#[test]
fn goto_implementation_separates_array_element_overloads() {
    let fx = fixture(ARRAY_OVERLOADS);
    assert!(implementation_names(&fx, "take(int[] a)").is_empty());
    assert!(implementation_names(&fx, "take(String[] a)").is_empty());
    assert!(implementation_names(&fx, "opts(Integer... a)").is_empty());
    assert!(implementation_names(&fx, "opts(String... a)").is_empty());
    assert!(implementation_names(&fx, "take(long[] a)").is_empty());
}

#[test]
fn override_family_follows_supertype_type_arguments() {
    let fx = fixture(
        r#"
class Base<T> {
    void put(T value) {}
}
class Sub extends Base<String> {
    void put(String value) {}
    void use(Sub s) {
        s.put("x");
    }
}
class User {
    void use(Base<String> b) {
        b.put("y");
    }
}
"#,
    );
    assert_eq!(
        reference_lines(&fx, "put(T value)", false),
        vec!["s.put(\"x\");".to_owned(), "b.put(\"y\");".to_owned()]
    );
    assert_eq!(
        implementation_names(&fx, "put(T value)"),
        vec!["put".to_owned()]
    );
}

#[test]
fn references_include_other_files_and_writes() {
    let fx = fixture(
        r#"
//- /a/Counter.java
package a;
public class Counter {
    public int val$0ue;
    void inc() { value++; }
}
//- /a/User.java
package a;
class User {
    int read(Counter c) { return c.value; }
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), true).unwrap();
    assert_eq!(refs.len(), 3, "声明 + 两处引用: {refs:?}");
    assert_eq!(refs.iter().filter(|r| r.is_declaration).count(), 1);
    assert_eq!(refs.iter().filter(|r| r.is_write).count(), 1);
    let user = fx.file_by_path("/a/User.java").file_id;
    assert!(refs.iter().any(|r| r.file_id == user));
}

#[test]
fn reference_receiver_scopes_preserve_shadowing() {
    let fx = fixture(
        r#"
class A { void ping() {} }
class B { void ping() {} }
class Use {
    void f(A first, B second) {
        { A target = first;
          target.ping(); // A
        }
        { B target = second;
          target.ping(); // B
        }
    }
}
"#,
    );
    assert_eq!(
        reference_lines(&fx, "ping() {}", false),
        ["target.ping(); // A"]
    );
}

#[test]
fn unicode_escaped_identifiers_are_semantic_references() {
    let fx = fixture(
        r#"
class Counter {
    private int va$0lue;
    int read() { return \u0076alue + \u0076\u0061lue; }
    String text() { return "\u0076alue"; }
    // \u0076alue is a comment, not a reference.
}
"#,
    );
    let pos = position(&fx);
    let file = fx.file().source;
    let text = file.text(&fx.db);
    let (_, def) = navigation::definition_at(&fx.db, file, pos.offset).unwrap();
    let refs = ide_db::search::find_references(&fx.db, crate::WindowScope::All, &def);
    let raw: Vec<_> = refs.iter().map(|r| &text[r.range]).collect();
    assert_eq!(raw, [r"\u0076alue", r"\u0076\u0061lue"]);
    assert!(ide_db::search::has_reference_in_file(
        &fx.db, file, &def, "value"
    ));
    let all = references::find_all_refs(&fx.db, crate::WindowScope::All, pos, false).unwrap();
    assert_eq!(all.len(), 2, "{all:?}");
}

#[test]
fn unicode_escaped_references_check_entire_token_and_lexical_context() {
    let fx = fixture(
        r#"
class Counter {
    int caf$0é;
    int caféOther;
    int read() { return caf\u00E9 + \u0063af\uu00e9 + c\u0061fé + caf\u00e9Other; }
    String text = \u0022caf\u00e9\u0022;
    \u002f\u002f caf\u00e9
    int other() { // \u000A return caf\u00e9;
    }
}
"#,
    );
    let pos = position(&fx);
    let file = fx.file().source;
    let text = file.text(&fx.db);
    let (_, def) = navigation::definition_at(&fx.db, file, pos.offset).unwrap();
    let refs = ide_db::search::find_references(&fx.db, crate::WindowScope::All, &def);
    let raw: Vec<_> = refs.iter().map(|r| &text[r.range]).collect();
    assert_eq!(
        raw,
        [r"caf\u00E9", r"\u0063af\uu00e9", r"c\u0061fé", r"caf\u00e9"]
    );
}

#[test]
fn references_keep_repeated_doc_links_separate_from_code() {
    let fx = fixture(
        r#"
class Counter {
    private int val$0ue;
    private int value$extra;
    /** {@link #value} and {@link #value}, not {@link #value$extra}. */
    int get() { return value + value$extra; }
}
"#,
    );
    let pos = position(&fx);
    let refs = references::find_all_refs(&fx.db, crate::WindowScope::All, pos, false).unwrap();
    assert_eq!(refs.len(), 3, "{refs:?}");
    let file = fx.file().source;
    let text = file.text(&fx.db);
    let (_, def) = navigation::definition_at(&fx.db, file, pos.offset).unwrap();
    let code = ide_db::search::find_references(&fx.db, crate::WindowScope::All, &def);
    assert_eq!(code.len(), 1);
    assert_eq!(
        code[0].range.start(),
        syntax::TextSize::from(text.find("value +").unwrap() as u32)
    );
    assert!(refs.iter().all(|r| &text[r.range] == "value"));
    assert_eq!(references::highlight_related(&fx.db, pos).unwrap().len(), 4);
}

#[test]
fn references_classify_field_access() {
    let fx = fixture(
        r#"
class Foo {
    int val$0ue;
    void f() {
        int a = value;
        value = 1;
        value += 2;
        value++;
    }
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("value".to_owned(), AccessKind::Read, UsageKind::Field),
            ("value".to_owned(), AccessKind::Write, UsageKind::Field),
            ("value".to_owned(), AccessKind::ReadWrite, UsageKind::Field),
            ("value".to_owned(), AccessKind::ReadWrite, UsageKind::Field),
        ]
    );
    // `is_write` 保持旧含义：写入或读写
    assert_eq!(refs.iter().filter(|r| r.is_write).count(), 3);
}

#[test]
fn references_classify_assignment_receiver_as_read() {
    let fx = fixture(
        r#"
class Holder { int b; }
class Main {
    Holder a$0 = new Holder();
    void f() {
        a.b = 1;
        a.b += 2;
    }
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("a".to_owned(), AccessKind::Read, UsageKind::Field),
            ("a".to_owned(), AccessKind::Read, UsageKind::Field),
        ]
    );
}

#[test]
fn highlight_related_stays_in_file() {
    let fx = fixture(
        r#"
class Main {
    void f() {
        int x$0 = 1;
        x = x + 1;
        x += 2;
    }
}
"#,
    );
    let highlights = references::highlight_related(&fx.db, position(&fx)).unwrap();
    assert_eq!(highlights.len(), 4);
    // 声明、简单赋值的左侧、复合赋值都算写入
    assert_eq!(highlights.iter().filter(|h| h.is_write).count(), 3);
}

#[test]
fn hover_shows_signature_and_docs() {
    let fx = fixture(
        r#"
class Main {
    /**
     * Adds two numbers.
     * @param a first
     * @return the sum
     */
    static int add(int a, int b) { return a + b; }
    void f() { ad$0d(1, 2); }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "static int add(int a, int b)");
    assert_eq!(result.info.container.as_deref(), Some("Main"));
    let docs = result.info.docs.as_deref().unwrap();
    assert!(docs.starts_with("Adds two numbers."), "{docs}");
    assert!(docs.contains("`a` — first"), "{docs}");
    assert!(result
        .info
        .to_markdown()
        .contains("```java\nstatic int add(int a, int b)\n```"));
}

#[test]
fn hover_shows_markdown_doc_comment() {
    let fx = fixture(
        r#"
//- /Main.java
class Main {
    /// Adds two numbers, see [Math#addExact(int, int)].
    ///
    /// @param a first
    static int add(int a, int b) { return a + b; }
    void f() { ad$0d(1, 2); }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    let docs = result.info.docs.as_deref().unwrap();
    assert!(
        docs.starts_with("Adds two numbers, see `Math.addExact(int, int)`."),
        "{docs}"
    );
    assert!(docs.contains("`a` — first"), "{docs}");
}

#[test]
fn hover_shows_type_parameter_docs() {
    let cases = [
        (
            r#"
class Main {
    /**
     * @param <E> the {@link List}'s element type
     * @param e1 the element
     */
    static <E> E first(E e1) { return e1; }
    void f() { fi$0rst("x"); }
}
"#,
            "- `<E>` — the `List`'s element type\n- `e1` — the element",
        ),
        (
            r#"
/**
 * @param <T> the value type
 * @param <U>
 */
class Box<T, U> {}
class Main { Bo$0x<String, Integer> box; }
"#,
            "- `<T>` — the value type\n- `<U>`",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        let docs = result.info.docs.as_deref().unwrap();
        assert!(docs.contains(expected), "{docs}");
    }
}

#[test]
fn hover_inherits_docs_from_overridden_method() {
    let fx = fixture(
        r#"
interface Shape {
    /** The area. */
    double area();
}
class Circle implements Shape {
    public double ar$0ea() { return 1; }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(
        result.info.docs.as_deref(),
        Some("指定者：Shape 中的 area\n\nThe area."),
    );
    // 文档来自父类时注明覆写
    let fx = fixture(
        r#"
class Base {
    /** Runs the job. */
    void run() {}
}
class Sub extends Base {
    void ru$0n() {}
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(
        result.info.docs.as_deref(),
        Some("覆写：Base 中的 run\n\nRuns the job."),
    );
}

/// `{@inheritDoc}` 或缺失的正文用最近的被覆写方法的正文补上，块标签保留自己的。只接受单一纯段落，
/// 其余照旧。
#[test]
fn hover_fills_main_description_from_overridden_method() {
    let docs = |text: &str| {
        let fx = fixture(text);
        hover::hover(&fx.db, crate::WindowScope::All, position(&fx))
            .unwrap()
            .info
            .docs
            .unwrap_or_default()
    };
    // `parent` 是父类方法的整段注释，`child` 是子类方法的
    let pair = |parent: &str, child: &str| {
        docs(&format!(
            "class Base {{\n    {parent}\n    int size() {{ return 1; }}\n}}\nclass Child extends Base {{\n    {child}\n    public int si$0ze() {{ return 2; }}\n}}\n"
        ))
    };
    let base = "/**\n     * Returns the size of {@code this}.\n     * @return the size\n     */";
    let ret = "**返回**\n\n- n";

    // 就地展开，前后文字保留；正文缺失时整段补上
    assert_eq!(
        pair(base, "/** {@inheritDoc}\n     * @return n */"),
        format!("Returns the size of `this`.\n\n{ret}")
    );
    assert_eq!(
        pair(base, "/** Before. {@inheritDoc} After. */"),
        "Before. Returns the size of `this`. After."
    );
    assert_eq!(
        pair(base, "/** @return n */"),
        format!("Returns the size of `this`.\n\n{ret}")
    );
    // 接口方法同样
    let fx = docs(
        "interface Seq {\n    /** Returns the element at {@code index}. */\n    Object get(int index);\n}\nabstract class AbstractSeq implements Seq {\n    /**\n     * {@inheritDoc}\n     *\n     * @throws IndexOutOfBoundsException {@inheritDoc}\n     */\n    public abstract Object g$0et(int index);\n}\n",
    );
    assert_eq!(
        fx,
        "Returns the element at `index`.\n\n**抛出**\n\n- `IndexOutOfBoundsException`"
    );

    // 以下都照旧（与 main 相同）
    let unchanged = [
        // 父类正文不是单一纯段落：代码块、未闭合的反引号、清单、多段
        "/** <pre>example();</pre> */",
        "/** {@code `} */",
        "/** <ul><li>Read.</li><li>Write.</li></ul> */",
        "/** One.\n     * <p>Two. */",
        // 父类正文自己也是 {@inheritDoc}：只展开一层
        "/** {@inheritDoc} Base. */",
        // 渲染成空串的正文不算缺失
        "/** <img src=\"d.png\"> */",
    ];
    for parent in unchanged {
        assert_eq!(
            pair(
                parent,
                "/** Supported: {@inheritDoc} Done.\n     * @return n */"
            ),
            format!("Supported:  Done.\n\n{ret}"),
            "{parent}"
        );
    }
    // 父类方法没有文档时用接口的；都有时取被覆写方法顺序里的第一个（父类在接口之前）
    let both = |class_doc: &str| {
        docs(&format!(
            "interface Sized {{\n    /** Interface doc. */\n    int size();\n}}\nclass Base {{\n    {class_doc}\n    public int size() {{ return 1; }}\n}}\nclass Child extends Base implements Sized {{\n    /** @return n */\n    public int si$0ze() {{ return 2; }}\n}}\n"
        ))
    };
    assert_eq!(both(""), format!("Interface doc.\n\n{ret}"));
    assert_eq!(both("/** Class doc. */"), format!("Class doc.\n\n{ret}"));
    // 较近的方法有正文但不合格时照旧，不用更远的祖先的
    assert_eq!(both("/** One.\n     * <p>Two. */"), ret);
    // 超过 2 KB 的正文
    let long = format!("/** {} */", "word ".repeat(500));
    assert_eq!(pair(&long, "/** @return n */"), ret);
    // 子类自己的字面 {@inheritDoc}、渲染成空串的正文
    assert_eq!(
        pair(base, "/** Write {@code {@inheritDoc}} in source. */"),
        "Write `{@inheritDoc}` in source."
    );
    assert_eq!(
        pair(base, "/** <img src=\"d.png\">\n     * @return n */"),
        ret
    );
    // 只从真正被覆写的方法继承：私有方法、静态方法不算
    assert_eq!(
        docs("class Base {\n    /** Base private. */\n    private int size() { return 1; }\n}\nclass Child extends Base {\n    /** @return n */\n    public int si$0ze() { return 2; }\n}\n"),
        ret
    );
    assert_eq!(
        docs("class Base {\n    /** Static utility. */\n    static int size() { return 1; }\n}\nclass Child extends Base {\n    /** @return n */\n    int si$0ze() { return 2; }\n}\n"),
        ret
    );
    // 没有文档：照旧整份继承最近带文档的方法
    assert_eq!(
        pair(base, "public int unused() { return 0; }"),
        "覆写：Base 中的 size\n\nReturns the size of `this`.\n\n**返回**\n\n- the size"
    );
    // 循环继承不会卡住
    let cycle = docs(
        "class A extends B {\n    /** {@inheritDoc} A. */\n    void r$0un() {}\n}\nclass B extends A {\n    /** {@inheritDoc} B. */\n    void run() {}\n}\n",
    );
    assert!(cycle.contains("A."), "{cycle}");
}

/// 声明上的注解列在签名前面，一个注解一行，保留参数。
#[test]
fn hover_lists_annotations_on_the_declaration() {
    let cases = [
        (
            "@Service\n@Transactional(rollbackFor = Exception.class)\nclass Order$0Service {}",
            "@Service\n@Transactional(rollbackFor = Exception.class)\nclass OrderService",
        ),
        (
            "class Main {\n    @Override\n    public String to$0String() { return \"x\"; }\n}",
            "@Override\npublic String toString()",
        ),
        (
            "class Main {\n    @Autowired(required = false)\n    private int cou$0nt;\n}",
            "@Autowired(required = false)\nprivate int count",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        assert_eq!(result.info.signature, expected, "{source}");
    }
}

#[test]
fn hover_decimal_float_constants_match_java_binary32_rounding() {
    let fx = fixture(
        r#"
class HoverRounding {
    static final boolean FIRST = 1.000000059604644775390651469779601696885595885078146238811314105987548828125f == 1.0f;
    static final boolean SECOND = 1.000000178813934326171848530220398303114404114921853761188685894012451171875f == 1.0000002384185791015625f;
    static final boolean CONTROL = 1.25f == 1.25f;
}
"#,
    );
    for (name, expected) in [("FIRST", "false"), ("SECOND", "false"), ("CONTROL", "true")] {
        let result = hover::hover(&fx.db, crate::WindowScope::All, position_at(&fx, name)).unwrap();
        assert_eq!(
            result.info.signature,
            format!("static final boolean {name} = {expected}")
        );
    }
}

/// 枚举常量带上构造参数的原文，有类体时加 `{...}`，另起一行显示序数。
#[test]
fn hover_shows_enum_constant_arguments_and_ordinal() {
    let cases = [
        (
            "enum OperationType {\n    CREATE(\"1\", \"提交订单\"),\n    UPDATE(\"2\", \"修改订单\");\n}\nclass Main { void f() { OperationType c = OperationType.CR$0EATE; } }",
            "OperationType CREATE(\"1\", \"提交订单\")\n// 枚举常量序数: 0",
        ),
        (
            "enum OperationType {\n    CREATE(\"1\", \"提交订单\"),\n    UPDATE(\"2\", \"修改订单\");\n}\nclass Main { void f() { OperationType c = OperationType.UP$0DATE; } }",
            "OperationType UPDATE(\"2\", \"修改订单\")\n// 枚举常量序数: 1",
        ),
        (
            "enum E {\n    WITH_BODY(\"3\") { void m() {} },\n    PLAIN;\n}\nclass Main { void f() { E e = E.WI$0TH_BODY; } }",
            "E WITH_BODY(\"3\") {...}\n// 枚举常量序数: 0",
        ),
        (
            "enum Code {\n    LONG(\n        \"a\",\n        2\n    );\n    Code(String s, int n) {}\n}\nclass Main { void f() { Code c = Code.LO$0NG; } }",
            "Code LONG(\"a\", 2)\n// 枚举常量序数: 0",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        assert_eq!(result.info.signature, expected, "{source}");
    }
}

/// 注解元素带上默认值：`String value() default ""`。
#[test]
fn hover_shows_annotation_element_default_value() {
    let cases = [
        (
            "@interface Marker {\n    String va$0lue() default \"\";\n}",
            "String value() default \"\"",
        ),
        (
            "@interface Marker {\n    int cou$0nt() default 3;\n}",
            "int count() default 3",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        assert_eq!(result.info.signature, expected, "{source}");
    }
}

/// 字段的文档注释挂在 FIELD_DECL 上：没有初始值、`final`、注解、数组、一行声明多个变量
/// 和 Lombok 访问器都要找得到。
#[test]
fn hover_scientific_float_strings_match_java() {
    let fx = fixture(
        r#"
class FloatStringsHover {
    static final String FLOAT_TEXT = "" + 1.4e-45f;
    static final String DOUBLE_TEXT = "" + 4.9e-324;
    static final String NORMAL_TEXT = "" + 1e7f + ":" + 1.5f;
}
"#,
    );
    for (name, expected) in [
        ("FLOAT_TEXT", r#"= "1.4E-45""#),
        ("DOUBLE_TEXT", r#"= "4.9E-324""#),
        ("NORMAL_TEXT", r#"= "1.0E7:1.5""#),
    ] {
        let result = hover::hover(&fx.db, crate::WindowScope::All, position_at(&fx, name)).unwrap();
        assert!(
            result.info.signature.ends_with(expected),
            "{}",
            result.info.signature
        );
    }
}

#[test]
fn hover_shows_field_docs_without_initializer() {
    let cases = [
        ("int count;", "this.cou$0nt"),
        ("int count = 0;", "this.cou$0nt"),
        ("final int count;", "this.cou$0nt"),
        ("@Deprecated int count;", "this.cou$0nt"),
        ("int[] count;", "this.cou$0nt"),
        ("int other, count;", "this.cou$0nt"),
        ("int count, other = 1;", "this.cou$0nt"),
        ("@lombok.Getter int count;", "getCou$0nt()"),
        ("@lombok.Setter int count;", "setCou$0nt(1)"),
    ];
    for (field, use_site) in cases {
        let fx = fixture(&format!(
            "class Main {{\n    /** Docs. */ {field}\n    Main() {{ count = 1; }}\n    void f() {{ Object o = {use_site}; }}\n}}\n"
        ));
        let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        assert_eq!(
            result.info.docs.as_deref(),
            Some("Docs."),
            "{field} / {use_site}"
        );
    }
}

/// 悬停的最后一行是定义所在的模块；不属于任何模块的文件没有这一行，补全项的文档也没有。
#[test]
fn hover_ends_with_the_module_of_the_definition() {
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /common/src/com/example/OperationType.java
package com.example;
/** Order operations. */
public enum OperationType { CREATE, UPDATE }
//- /app/src/com/example/Main.java
package com.example;
class Main { Object o = OperationType.CRE$0ATE; OperationType t; }
"#,
    );
    let before = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(before.info.docs, None, "不属于模块的文件没有这一行");

    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (module, path) in [
        (0, "/common/src/com/example/OperationType.java"),
        (1, "/app/src/com/example/Main.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |name: &str, dependencies: Vec<Dependency>| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        compilations: Default::default(),
        language_level: None,
        test_language_level: None,
        api_release: None,
        preview: false,
        dependencies,
        output_dirs: Vec::new(),
        encoding: None,
        replaced_jars: Vec::new(),
        repackaged_jars: Vec::new(),
        spring_active_profiles: None,
        rules: Default::default(),
        artifact: None,
        transitive_dependencies: false,
        source_sets: Vec::new(),
    };
    let project = ProjectGraph {
        modules: vec![
            module("common", Vec::new()),
            module(
                "app",
                vec![Dependency {
                    target: DependencyTarget::Module(ModuleId(0)),
                    scope: Scope::Compile,
                }],
            ),
        ],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    // 枚举常量没有自己的文档：这一行就是文档
    let constant = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(constant.info.docs.as_deref(), Some("模块：`common`"));
    // 类型有文档：接在后面，中间一条分隔线
    let main = fx.file_by_path("/app/src/com/example/Main.java");
    let offset = main.source.text(&fx.db).find("OperationType t").unwrap() as u32;
    let ty = hover::hover(
        &fx.db,
        crate::WindowScope::All,
        crate::FilePosition {
            file_id: main.file_id,
            offset: offset.into(),
        },
    )
    .unwrap();
    assert_eq!(
        ty.info.docs.as_deref(),
        Some("Order operations.\n\n---\n\n模块：`common`"),
    );
    // 补全项的文档不带这一行
    let (_, def) = crate::navigation::definition_at(&fx.db, main.source, offset.into()).unwrap();
    assert_eq!(
        hover::hover_for_definition(&fx.db, &def).docs.as_deref(),
        Some("Order operations."),
    );
}

/// 菱形匿名类和写明类型实参的一样：成员找得到，改名时每处只改一次，没覆写到的方法不动。
#[test]
fn diamond_anonymous_class_is_a_class_of_its_own() {
    let source = |shape: &str, own: &str, used: &str| {
        format!(
            r#"
//- /Shape.java
abstract class Shape<T> {{ T last() {{ return null; }} abstract void {shape}(T value); }}
//- /Main.java
class Main {{
    static void take(Shape<? super String> shape) {{ shape.draw("a"); }}
    void f() {{
        take(new Shape<>() {{
            void draw(String value) {{ last().trim(); }}
            private void draw(Integer value) {{}}
        }});
        var shape = new Shape<>() {{
            int {own};
            void draw(Object value) {{ size = 1; }}
        }};
        shape.{used} = 2;
    }}
}}
"#
        )
    };
    let renamed = |source: &str, name: &str| {
        let fx = fixture(source);
        let scope = crate::WindowScope::All;
        let change = crate::rename::rename(&fx.db, scope, position(&fx), name).unwrap();
        apply_change(&fx, &change)
    };
    let main_text = |files: &[(String, String)]| {
        let main = files.iter().find(|(path, _)| path == "/Main.java");
        main.unwrap().1.clone()
    };
    let files = renamed(&source("dr$0aw", "size", "size"), "paint");
    let main = main_text(&files);
    assert!(main.contains("shape.paint(\"a\")"), "{main}");
    assert!(main.contains("void paint(String value)"), "{main}");
    assert!(main.contains("void paint(Object value)"), "{main}");
    assert!(main.contains("void draw(Integer value)"), "{main}");
    let files = renamed(&source("draw", "size", "si$0ze"), "count");
    let main = main_text(&files);
    assert_eq!(main.matches("count").count(), 3, "{main}");

    let fx = fixture(&source("dr$0aw", "size", "size"));
    let found =
        navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(found.info.len(), 2, "{:?}", found.info);
    let fx = fixture(&source("draw", "size", "size").replace("last().trim", "la$0st().trim"));
    let hover = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(hover.info.signature, "String last()");
}

/// The body can also declare a private overload, which overrides nothing.
#[test]
fn rename_leaves_private_overloads_of_diamond_bodies_alone() {
    let fx = fixture(
        r#"
//- /Main.java
interface Sink<T> { void accept(T value); }
class Main {
    void f() {
        new Sink<>() {
            public void accept(Object value) { accept(value.toString()); }
            private void acc$0ept(String text) {}
        }.accept(1);
    }
}
"#,
    );
    let scope = crate::WindowScope::All;
    let change = crate::rename::rename(&fx.db, scope, position(&fx), "fresh").unwrap();
    let main = apply_change(&fx, &change).remove(0).1;
    assert_eq!(main.matches("fresh").count(), 2, "{main}");
    assert!(main.contains("fresh(value.toString())"), "{main}");
}

#[test]
fn hover_substitutes_inferred_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Box<T> {
    Box(T t) {}
}
class Main {
    void f() {
        Box<String> b = new Bo$0x<>("d");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "Box(String t)");
}

#[test]
fn hover_keeps_constructor_signature_with_explicit_type_arguments() {
    let fx = fixture(
        r#"
class Box<T> {
    Box(T t) {}
}
class Main {
    void f() {
        Box<String> b = new Bo$0x<String>("d");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "Box(String t)");
}

#[test]
fn hover_keeps_method_signature_for_generic_method_calls() {
    let fx = fixture(
        r#"
class Main {
    static <T> T id(T t) { return t; }
    void f() {
        String s = id$0("x");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "static String id(String t)");
}

#[test]
fn signature_help_substitutes_inferred_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Box<T> {
    Box(T t) {}
}
class Main {
    void f() {
        Box<String> b = new Box<>($0"d");
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures.len(), 1);
    assert_eq!(help.signatures[0].label, "Box(String t)");
}

#[test]
fn signature_help_of_an_empty_diamond_uses_the_target() {
    let fx = fixture(
        r#"
interface Shelf<A, B> {}
class Box<T, U> implements Shelf<U, T> {
    Box(T t, U u) {}
}
class Main {
    void f() {
        Shelf<String, Integer> b = new Box<>($0);
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures[0].label, "Box(Integer t, String u)");
}

/// #581 审查：继承来的内部类用菱形创建时，构造器签名也要代入自己的类型实参
/// （`Sub extends Base<String>` 里 `new Inner<>(1)` 的 `U` 是 `Integer`），
/// 不能因为类型实参列表里还跟着外层实参就放弃。
#[test]
fn hover_substitutes_inherited_inner_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Base<T> {
    class Inner<U> {
        Inner(U u) {}
    }
}
class Sub extends Base<String> {
    void f() {
        new In$0ner<>(1);
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "Inner(Integer u)");
}

#[test]
fn signature_help_substitutes_inherited_inner_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Base<T> {
    class Inner<U> {
        Inner(U u) {}
    }
}
class Sub extends Base<String> {
    void f() {
        new Inner<>(1$0);
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures.len(), 1);
    assert_eq!(help.signatures[0].label, "Inner(Integer u)");
}

#[test]
fn signature_help_tracks_active_parameter() {
    let fx = fixture(
        r#"
class Main {
    void f(String s) {
        s.substring(1, $0);
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures.len(), 2);
    assert_eq!(help.active_parameter, Some(1));
    let active = &help.signatures[help.active_signature];
    assert_eq!(
        active.label,
        "String substring(int beginIndex, int endIndex)"
    );
    let (start, end) = active.params[1];
    assert_eq!(&active.label[start as usize..end as usize], "int endIndex");
}

#[test]
fn type_hierarchy_supers_and_subs() {
    let fx = fixture(
        r#"
interface Shape {}
class Cir$0cle implements Shape {}
class Dot extends Circle {}
"#,
    );
    let items = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();
    let supers: Vec<_> = hierarchy::supertypes(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
        .into_iter()
        .map(|n| n.name.to_string())
        .collect();
    assert!(supers.contains(&"Shape".to_owned()), "{supers:?}");
    assert!(supers.contains(&"Object".to_owned()), "{supers:?}");
    let subs: Vec<_> = hierarchy::subtypes(
        &fx.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&fx.db),
        &key,
    )
    .into_iter()
    .map(|n| n.name.to_string())
    .collect();
    assert_eq!(subs, ["Dot"]);
}

#[test]
fn type_hierarchy_subtypes_reuses_the_direct_subtype_index() {
    let fx = fixture(
        r#"
interface Sha$0pe {}
class Circle implements Shape {}
class Square implements Shape {}
class Unrelated {}
"#,
    );
    let items = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();
    // 先建好索引；之后的子类型请求不应再逐个类查父类型。
    let _ = hir::source_direct_subtypes(&fx.db);
    let (subs, executions) = ide_db::record_executions(&fx.db, || {
        hierarchy::subtypes(
            &fx.db,
            crate::WindowScope::All,
            hir::Platform::of_workspace(&fx.db),
            &key,
        )
    });
    let names: Vec<_> = subs.into_iter().map(|n| n.name.to_string()).collect();
    assert_eq!(names, ["Circle", "Square"]);
    assert_eq!(
        executions.count("direct_supers_query_tracked"),
        0,
        "{executions:?}"
    );
}

#[test]
fn type_hierarchy_lists_local_and_anonymous_subtypes() {
    let fx = fixture(
        r#"
interface Sha$0pe {}
enum Kind implements Shape { ROUND { }, FLAT }
class Main {
    Shape a() { return new Shape() { }; }
    Shape b() {
        class Local implements Shape {}
        return new Local();
    }
}
"#,
    );
    let items = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();
    let mut subs: Vec<_> = hierarchy::subtypes(
        &fx.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&fx.db),
        &key,
    )
    .into_iter()
    .map(|n| n.name.to_string())
    .collect();
    subs.sort();
    assert_eq!(subs, ["Kind", "Local", "new Shape() {…}"]);
    // 枚举常量的类体是枚举的子类
    let fx = fixture("enum Ki$0nd { ROUND { }, FLAT }");
    let kind = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let subs: Vec<_> = hierarchy::subtypes(
        &fx.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&fx.db),
        kind[0].key.as_ref().unwrap(),
    )
    .into_iter()
    .map(|n| n.name.to_string())
    .collect();
    assert_eq!(subs, ["ROUND {…}"]);
}

#[test]
fn call_hierarchy_incoming_and_outgoing() {
    let fx = fixture(
        r#"
class Main {
    void leaf() {}
    void mid$0dle() { leaf(); leaf(); }
    void top() { middle(); }
}
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();

    let incoming = hierarchy::incoming_calls(
        &fx.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&fx.db),
        &key,
    );
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].target.name, "top");

    let outgoing = hierarchy::outgoing_calls(&fx.db, hir::Platform::of_workspace(&fx.db), &key);
    assert_eq!(outgoing.len(), 1);
    assert_eq!(outgoing[0].target.name, "leaf");
    assert_eq!(outgoing[0].ranges.len(), 2);
}

#[test]
fn call_hierarchy_from_field() {
    let fx = fixture(
        r#"
class Main {
    int cou$0nt;
    void read() { System.out.println(count); }
    void write() { count = 1; count++; }
    void other() {}
}
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).unwrap();
    assert_eq!(items[0].name, "count");
    let key = items[0].key.clone().unwrap();
    let mut incoming: Vec<(String, usize)> = hierarchy::incoming_calls(
        &fx.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&fx.db),
        &key,
    )
    .into_iter()
    .map(|c| (c.target.name.to_string(), c.ranges.len()))
    .collect();
    incoming.sort();
    assert_eq!(incoming, [("read".to_owned(), 1), ("write".to_owned(), 2)]);
}

#[test]
fn call_hierarchy_from_class_without_constructors_lists_instance_creations() {
    let fx = fixture(
        r#"
import java.util.*;
import java.util.function.*;
class Fo$0o {}
class Use {
    Foo field;
    Foo make() { return new Foo(); }
    List<Foo> list() { return new ArrayList<Foo>(); }
    Supplier<Foo> supplier() { return Foo::new; }
    Foo[] array() { return new Foo[2]; }
}
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).unwrap();
    assert_eq!(items[0].name, "Foo");
    let key = items[0].key.clone().unwrap();
    let mut incoming: Vec<String> = hierarchy::incoming_calls(
        &fx.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&fx.db),
        &key,
    )
    .into_iter()
    .map(|c| c.target.name.to_string())
    .collect();
    incoming.sort();
    assert_eq!(incoming, ["make", "supplier"]);
}

#[test]
fn call_hierarchy_from_class_uses_its_only_constructor() {
    let one = fixture(
        r#"
class Fo$0o { Foo(int x) {} }
class Use { Foo make() { return new Foo(1); } }
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&one.db, position(&one)).unwrap();
    let key = items[0].key.clone().unwrap();
    let incoming = hierarchy::incoming_calls(
        &one.db,
        crate::WindowScope::All,
        hir::Platform::of_workspace(&one.db),
        &key,
    );
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].target.name, "make");

    // 写了多个构造器时不知道指哪个；接口也不是调用层级的起点
    for text in [
        "class Fo$0o { Foo() {} Foo(int x) {} }",
        "interface Fo$0o {}",
    ] {
        let fx = fixture(text);
        assert!(
            hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).is_none(),
            "{text}"
        );
    }
}

#[test]
fn file_structure_is_nested() {
    let fx = fixture(
        r#"
class Outer {
    int a, b;
    Outer() {}
    void run(int n) {}
    enum Kind { X, Y }
}
"#,
    );
    let cu = base_db::parse(&fx.db, fx.file().source).tree();
    let nodes = structure::file_structure(&cu);
    assert_eq!(nodes.len(), 1);
    let names: Vec<&str> = nodes[0].children.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "Outer", "run", "Kind"]);
    let run = &nodes[0].children[3];
    assert_eq!(run.detail.as_deref(), Some("(int n): void"));
    let kind = &nodes[0].children[4];
    assert_eq!(kind.kind, SymbolKind::Enum);
    assert_eq!(kind.children.len(), 2);
}

#[test]
fn file_structure_keeps_c_style_array_dims() {
    let fx = fixture(
        r#"
class Legacy {
    int plain, legacy[], matrix[][];
    String[] names, grid[];
    int row()[] { return null; }
    int[] table()[] { return null; }
}
"#,
    );
    let cu = base_db::parse(&fx.db, fx.file().source).tree();
    let nodes = structure::file_structure(&cu);
    let details: Vec<(&str, Option<&str>)> = nodes[0]
        .children
        .iter()
        .map(|n| (n.name.as_str(), n.detail.as_deref()))
        .collect();
    assert_eq!(
        details,
        [
            ("plain", Some("int")),
            ("legacy", Some("int[]")),
            ("matrix", Some("int[][]")),
            ("names", Some("String[]")),
            ("grid", Some("String[][]")),
            ("row", Some("(): int[]")),
            ("table", Some("(): int[][]")),
        ]
    );
}

#[test]
fn folding_regions_from_comments() {
    let fx = fixture(
        "class Main {\n    //region helpers\n    void a() {}\n    // <editor-fold desc=\"more\">\n    void b() {}\n    // </editor-fold>\n    //endregion\n}\n",
    );
    let root = base_db::parse(&fx.db, fx.file().source).syntax_node();
    let text = root.text().to_string();
    let folds = structure::folding_ranges(&root);
    let regions: Vec<&str> = folds
        .iter()
        .filter(|f| f.kind == crate::FoldKind::Region)
        .map(|f| &text[usize::from(f.range.start())..usize::from(f.range.end())])
        .collect();
    assert!(
        regions
            .iter()
            .any(|r| r.starts_with("//region helpers") && r.ends_with("//endregion")),
        "{regions:?}"
    );
    assert!(
        regions
            .iter()
            .any(|r| r.starts_with("// <editor-fold") && r.ends_with("// </editor-fold>")),
        "{regions:?}"
    );
}

#[test]
fn document_links_in_comments_and_strings() {
    let fx = fixture(
        "/** See <a href=\"https://docs.oracle.com/javase/specs/\">JLS</a>. */\nclass Main {\n    // (details: https://example.org/a_(b)/c).\n    String u = \"http://localhost:8080/api?x=1\";\n    int https = 1; // not a link: https://\n}\n",
    );
    let root = base_db::parse(&fx.db, fx.file().source).syntax_node();
    let text = root.text().to_string();
    let links = structure::document_links(&root);
    let targets: Vec<&str> = links.iter().map(|(_, url)| url.as_str()).collect();
    assert_eq!(
        targets,
        [
            "https://docs.oracle.com/javase/specs/",
            "https://example.org/a_(b)/c",
            "http://localhost:8080/api?x=1",
        ]
    );
    for (range, url) in &links {
        assert_eq!(
            &text[usize::from(range.start())..usize::from(range.end())],
            url
        );
    }
}

#[test]
fn folding_and_matching_brace() {
    let fx = fixture("import a.B;\nimport a.C;\n\nclass Main {\n    void f() {\n    }\n}\n");
    let root = base_db::parse(&fx.db, fx.file().source).syntax_node();
    let folds = structure::folding_ranges(&root);
    assert!(folds.iter().any(|f| f.kind == crate::FoldKind::Imports));
    assert_eq!(
        folds
            .iter()
            .filter(|f| f.kind == crate::FoldKind::Region)
            .count(),
        2
    );

    let text = root.text().to_string();
    let open = text.find('{').unwrap() as u32;
    let close = text.rfind('}').unwrap() as u32;
    assert_eq!(
        structure::matching_brace(&root, open.into()),
        Some(close.into())
    );
    assert_eq!(
        structure::matching_brace(&root, close.into()),
        Some(open.into())
    );
}

#[test]
fn range_highlight_matches_full_highlight_at_token_boundaries() {
    let fx =
        fixture("class Foo { void before() {} void run(int α) { var next = α; } void after() {} }");
    let file = fx.file().source;
    let full = highlight::highlight(&fx.db, file, None);
    assert!(full.len() >= 7);
    for token in &full {
        for range in [
            token.range,
            TextRange::empty(token.range.start()),
            TextRange::empty(token.range.end()),
        ] {
            let expected: Vec<_> = full
                .iter()
                .copied()
                .filter(|hl| range.intersect(hl.range).is_some())
                .collect();
            assert_eq!(highlight::highlight(&fx.db, file, Some(range)), expected);
        }
    }
}

#[test]
fn semantic_highlight_distinguishes_symbols() {
    let fx = fixture(
        r#"
class Main {
    static final int LIMIT = 1;
    void f(int param) {
        int local = param + LIMIT;
    }
}
"#,
    );
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    let ranges = highlight::highlight(&fx.db, file, None);
    let tag_of = |needle: &str, nth: usize| {
        let (start, _) = text.match_indices(needle).nth(nth).unwrap();
        ranges
            .iter()
            .find(|hl| usize::from(hl.range.start()) == start)
            .unwrap_or_else(|| panic!("`{needle}` 没有被高亮"))
    };
    assert_eq!(tag_of("Main", 0).tag, HlTag::Symbol(SymbolKind::Class));
    assert_eq!(tag_of("param", 1).tag, HlTag::Symbol(SymbolKind::Param));
    assert_eq!(tag_of("local", 0).tag, HlTag::Symbol(SymbolKind::Local));
    let limit = tag_of("LIMIT", 1);
    assert_eq!(limit.tag, HlTag::Symbol(SymbolKind::Field));
    assert!(limit.mods.contains(crate::HlMods::STATIC));
    assert!(limit.mods.contains(crate::HlMods::READONLY));
    assert!(!limit.mods.contains(crate::HlMods::DECLARATION));
}

// ---------------------------------------------------------------------------
// 修改代码
// ---------------------------------------------------------------------------

/// 把修改应用到 fixture 的文件上，返回 `路径 → 新文本`。
fn apply_change(fx: &Fixture, change: &crate::SourceChange) -> Vec<(String, String)> {
    let mut res = Vec::new();
    for (file_id, edits) in &change.edits {
        let file = fx
            .files
            .iter()
            .find(|f| f.file_id == *file_id)
            .expect("修改了 fixture 之外的文件");
        let mut text = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            text.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        res.push((file.path.clone(), text));
    }
    res.sort();
    res
}

fn assist(fx: &Fixture, id: &str) -> Option<String> {
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let found = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .find(|a| a.id == id)?;
    Some(apply_change(fx, &found.change).remove(0).1)
}

/// 给 fixture 里的文件装上模块和源码根：包声明与目录的检查、移动文件都要用到。
fn assign_source_roots(fx: &mut Fixture, roots: &[(&str, base_db::SourceRootKind)]) {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRoot,
    };
    use std::{path::PathBuf, sync::Arc};

    let source_roots: Vec<SourceRoot> = roots
        .iter()
        .map(|(path, kind)| SourceRoot {
            path: PathBuf::from(path),
            kind: *kind,
        })
        .collect();
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for file in &fx.files {
        let dir = base_db::file_dir(&file.path);
        let root = source_roots
            .iter()
            .filter(|root| {
                let path = root.path.to_string_lossy().replace('\\', "/");
                base_db::dir_is_within(&dir, path.trim_end_matches('/'))
            })
            .max_by_key(|root| root.path.components().count())
            .map(|root| root.kind)
            .unwrap_or(base_db::SourceRootKind::Main);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(0)),
                    root,
                },
            },
        );
    }
    let project = ProjectGraph {
        modules: vec![ModuleData {
            name: "app".to_owned(),
            root: PathBuf::from("/app"),
            source_roots,
            compilations: Default::default(),
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            rules: Default::default(),
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        }],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));
}

#[test]
fn assist_package_mismatch_changes_package_to_directory() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/com/example/Wrong.java
package com.b$0bb.demo;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "change_package").expect("应当提供改包声明的修复");
    assert_eq!(text, "package com.example;\n\nclass Wrong {}\n");
}

/// 文件就在源码根下：目录对应的包是默认包，删掉多余的包声明。
#[test]
fn assist_package_mismatch_removes_package_in_source_root() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/Wrong.java
package com.b$0bb.demo;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "change_package").expect("应当提供删除包声明的修复");
    assert_eq!(text, "class Wrong {}\n");
}

fn package_mismatch_actions(
    fx: &Fixture,
    window: crate::WindowScope,
) -> Vec<crate::assists::Assist> {
    let (_, file_id, offset) = fx.position();
    crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(offset),
        },
        window,
    )
}

#[test]
fn assist_package_mismatch_updates_all_affected_source_files() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/newpkg/Moved.java
package ol$0d;
public class Moved { public static int n() { return Helper.value(); } }
//- /app/src/main/java/old/Helper.java
package old;
public class Helper { public static int value() { return 7; } }
//- /app/src/main/java/old/Same.java
package old;
public class Same { public static int n() { return Moved.n(); } }
//- /app/src/main/java/client/Explicit.java
package client;
import old.Moved;
class Explicit { int n() { return Moved.n(); } }
//- /app/src/main/java/client/Wildcard.java
package client;
import old.*;
class Wildcard { int n() { return Moved.n(); } }
//- /app/src/main/java/client/Static.java
package client;
import static old.Moved.n;
class Static { int call() { return n(); } }
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let actions = package_mismatch_actions(&fx, crate::WindowScope::All);
    let fix = actions.iter().find(|a| a.id == "change_package").unwrap();
    assert!(fix.change.file_renames.is_empty());
    assert!(fix.change.file_creates.is_empty());
    let edited = apply_change(&fx, &fix.change);
    let get = |name: &str| {
        edited
            .iter()
            .find(|(path, _)| path.ends_with(name))
            .map(|(_, text)| text.as_str())
            .unwrap_or_else(|| panic!("{name} missing from edits: {edited:?}"))
    };
    assert!(get("Moved.java").contains("package newpkg;"));
    assert!(get("Moved.java").contains("import old.Helper;"));
    assert!(get("Same.java").contains("import newpkg.Moved;"));
    assert!(get("Explicit.java").contains("import newpkg.Moved;"));
    assert!(get("Wildcard.java").contains("import newpkg.Moved;"));
    assert!(get("Wildcard.java").contains("import old.*;"));
    assert!(get("Static.java").contains("import static newpkg.Moved.n;"));
    assert!(actions.iter().any(|a| a.id == "move_to_package"));
}

#[test]
fn assist_package_mismatch_removes_wildcards_when_old_package_vanishes() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/newpkg/Moved.java
package old.de$0ep;
import old.deep.*;
public class Moved { public static int n() { return 7; } }
//- /app/src/main/java/client/Used.java
package client;
import old.deep.*;
class Used { int n() { return Moved.n(); } }
//- /app/src/main/java/client/Unused.java
package client;
import old.deep.*;
class Unused {}
//- /app/src/main/java/client/StaticWildcard.java
package client;
import static old.deep.Moved.*;
class StaticWildcard { int call() { return n(); } }
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let actions = package_mismatch_actions(&fx, crate::WindowScope::All);
    let fix = actions.iter().find(|a| a.id == "change_package").unwrap();
    let edited = apply_change(&fx, &fix.change);
    let get = |name: &str| {
        edited
            .iter()
            .find(|(path, _)| path.ends_with(name))
            .map(|(_, text)| text.as_str())
            .unwrap_or_else(|| panic!("{name} missing from edits: {edited:?}"))
    };
    assert!(!get("Moved.java").contains("import old.deep.*;"));
    assert!(!get("Used.java").contains("import old.deep.*;"));
    assert!(get("Used.java").contains("import newpkg.Moved;"));
    assert!(!get("Unused.java").contains("import old.deep.*;"));
    assert!(get("StaticWildcard.java").contains("import static newpkg.Moved.*;"));
}

#[test]
fn assist_package_mismatch_removes_declaration_and_adds_needed_import() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/Moved.java
package ol$0d;
class Moved { int n() { return Helper.value(); } }
//- /app/src/main/java/old/Helper.java
package old;
public class Helper { public static int value() { return 7; } }
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let actual = assist(&fx, "change_package").unwrap();
    assert!(!actual.contains("package old;"), "{actual}");
    assert!(actual.contains("import old.Helper;"), "{actual}");
}

#[test]
fn assist_package_mismatch_withholds_unsafe_declaration_edit_but_keeps_file_move() {
    for (moved, other) in [
        (
            "public class Moved {}",
            "//- /app/src/main/java/client/Use.java
package client; class Use { old.Moved m; }",
        ),
        (
            "public class Moved { int n() { return Helper.value(); } }",
            "//- /app/src/main/java/old/Helper.java
package old; class Helper { static int value() { return 7; } }",
        ),
        (
            "public class Moved {}",
            "//- /app/src/main/java/newpkg/Other.java
package newpkg; class Moved {}",
        ),
    ] {
        let mut fx = fixture(&format!(
            "//- /app/src/main/java/newpkg/Moved.java
package ol$0d;
{moved}
{other}
"
        ));
        assign_source_roots(
            &mut fx,
            &[("/app/src/main/java", base_db::SourceRootKind::Main)],
        );
        let actions = package_mismatch_actions(&fx, crate::WindowScope::All);
        assert!(
            !actions.iter().any(|a| a.id == "change_package"),
            "{other}: {actions:?}"
        );
        assert!(
            actions.iter().any(|a| a.id == "move_to_package"),
            "{other}: {actions:?}"
        );
    }
}

#[test]
fn assist_package_mismatch_refuses_to_empty_exported_or_opened_module_packages() {
    for directive in ["exports old;", "opens old;"] {
        for surviving in [false, true] {
            let other = if surviving {
                "//- /app/src/main/java/old/Helper.java\npackage old; class Helper {}\n"
            } else {
                ""
            };
            let mut fx = fixture(&format!(
                "//- /app/src/main/java/module-info.java\nmodule app {{ {directive} }}\n                 //- /app/src/main/java/newpkg/Moved.java\npackage ol$0d; public class Moved {{}}\n{other}"
            ));
            assign_source_roots(
                &mut fx,
                &[("/app/src/main/java", base_db::SourceRootKind::Main)],
            );
            let actions = package_mismatch_actions(&fx, crate::WindowScope::All);
            assert_eq!(
                actions.iter().any(|a| a.id == "change_package"),
                surviving,
                "{directive}, surviving={surviving}: {actions:?}"
            );
            assert!(actions.iter().any(|a| a.id == "move_to_package"));
        }
    }
}

#[test]
fn assist_package_mismatch_refuses_unnamed_package_in_named_module() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/module-info.java
module app {}
//- /app/src/main/java/Moved.java
package ol$0d;
public class Moved {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let actions = package_mismatch_actions(&fx, crate::WindowScope::All);
    assert!(
        !actions.iter().any(|a| a.id == "change_package"),
        "{actions:?}"
    );
    assert!(actions.iter().any(|a| a.id == "move_to_package"));
}

#[test]
fn assist_package_mismatch_only_edits_the_request_window() {
    use base_db::{ScopeContents, WindowFiles, WindowProject};
    use std::sync::Arc;
    let mut fx = fixture(
        r#"
//- /app/src/main/java/newpkg/Moved.java
package ol$0d;
public class Moved {}
//- /app/src/main/java/old/User.java
package old;
class User { Moved value; }
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let (_, file_id, _) = fx.position();
    let scope = ScopeContents::builder(
        Arc::new(WindowProject::default()),
        Arc::new(WindowFiles {
            open: [file_id].into_iter().collect(),
            ..WindowFiles::default()
        }),
    )
    .new(&fx.db);
    let actions = package_mismatch_actions(&fx, crate::WindowScope::Window(scope));
    let action = actions.iter().find(|a| a.id == "change_package").unwrap();
    let edited: Vec<_> = action.change.edits.iter().map(|(file, _)| *file).collect();
    assert_eq!(edited, [file_id]);
    assert!(
        actions.iter().any(|a| a.id == "move_to_package"),
        "{actions:?}"
    );
}

#[test]
fn assist_package_mismatch_moves_file_to_declared_package() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/x/y/Wrong.java
package a.$0b;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let (_, file_id, offset) = fx.position();
    let assists = crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(offset),
        },
        crate::WindowScope::All,
    );
    let found = assists
        .iter()
        .find(|a| a.id == "move_to_package")
        .expect("应当提供移动文件的修复");
    assert!(found.change.edits.is_empty(), "{:?}", found.change);
    assert_eq!(
        found.change.file_renames,
        [(file_id, "../../a/b/Wrong.java".to_owned())]
    );

    // 只在包声明的诊断范围上提供
    let class_offset = fx.file().source.text(&fx.db).find("class").unwrap() as u32;
    let elsewhere = crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(class_offset.into()),
        },
        crate::WindowScope::All,
    );
    assert!(
        !elsewhere.iter().any(|a| a.id == "move_to_package"),
        "{elsewhere:?}"
    );
}

/// 目标目录里已经有同名文件时不提供移动，免得覆盖。
#[test]
fn assist_package_mismatch_move_is_absent_when_target_exists() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/x/y/Wrong.java
package a.$0b;

class Wrong {}
//- /app/src/main/java/a/b/Wrong.java
package a.b;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let (_, file_id, offset) = fx.position();
    let assists = crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(offset),
        },
        crate::WindowScope::All,
    );
    assert!(
        !assists.iter().any(|a| a.id == "move_to_package"),
        "{assists:?}"
    );
}

#[test]
fn assist_add_package_declaration_from_directory() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/com/example/Wrong.java
$0class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "add_package").expect("应当提供添加包声明的修复");
    assert_eq!(text, "package com.example;\n\nclass Wrong {}\n");
}

#[test]
fn assist_add_package_declaration_after_a_byte_order_mark() {
    let mut fx = fixture("//- /app/src/main/java/com/example/Empty.java\n\u{feff}$0\n");
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "add_package").expect("应当提供添加包声明的修复");
    assert_eq!(text, "\u{feff}package com.example;\n\n\n");
}

fn add_package_actions(fx: &Fixture, window: crate::WindowScope) -> Vec<crate::assists::Assist> {
    let (_, file_id, offset) = fx.position();
    crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(offset),
        },
        window,
    )
}

#[test]
fn assist_add_package_updates_unnamed_package_clients_and_keeps_header() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/newpkg/Moved.java
// License header
$0public class Moved { public static int n() { return 7; } }
//- /app/src/main/java/Run.java
class Run { int n() { return Moved.n(); } }
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let actions = add_package_actions(&fx, crate::WindowScope::All);
    let fix = actions.iter().find(|a| a.id == "add_package").unwrap();
    assert!(fix.change.file_renames.is_empty());
    assert!(fix.change.file_creates.is_empty());
    let edited = apply_change(&fx, &fix.change);
    let get = |name: &str| {
        edited
            .iter()
            .find(|(path, _)| path.ends_with(name))
            .map(|(_, text)| text.as_str())
            .unwrap_or_else(|| panic!("{name} missing from edits: {edited:?}"))
    };
    assert!(get("Moved.java").starts_with("// License header\npackage newpkg;"));
    assert!(get("Run.java").contains("import newpkg.Moved;"));
}

#[test]
fn assist_add_package_preserves_bom_and_same_file_dependencies() {
    let mut fx = fixture(
        "//- /app/src/main/java/newpkg/Moved.java\n\u{feff}// Header\n$0public class Moved { Helper h = new Helper(); }\nclass Helper {}\n",
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let edited = assist(&fx, "add_package").expect("both types move together");
    assert!(
        edited.starts_with("\u{feff}// Header\npackage newpkg;"),
        "{edited:?}"
    );
    assert!(edited.contains("class Helper {}"), "{edited}");
    assert!(!edited.contains("import Helper"), "{edited}");
}

#[test]
fn assist_add_package_keeps_declaration_documentation_attached() {
    for docs in ["/** Class documentation. */", "/// Class documentation."] {
        let mut fx = fixture(&format!(
            "//- /app/src/main/java/newpkg/Moved.java
// License header
$0{docs}
public class Moved {{}}
"
        ));
        assign_source_roots(
            &mut fx,
            &[("/app/src/main/java", base_db::SourceRootKind::Main)],
        );
        let edited = assist(&fx, "add_package").unwrap();
        assert!(
            edited.contains(&format!(
                "// License header
package newpkg;

{docs}
public class"
            )),
            "{edited:?}"
        );
    }
}

#[test]
fn assist_add_package_refuses_public_unnamed_package_dependencies() {
    for moved in [
        "public class Moved { Helper h = new Helper(); }",
        "public class Moved { int n() { return Helper.value(); } }",
        "public class Moved extends Helper {}",
        "public class Moved { java.util.function.Supplier<Helper> h = Helper::new; }",
        "public class Moved { int n() { return Helper.VALUE; } }",
    ] {
        let mut fx = fixture(&format!(
            "//- /app/src/main/java/newpkg/Moved.java\n$0{moved}\n//- /app/src/main/java/Helper.java\npublic class Helper {{ public static int value() {{ return 7; }} public static final int VALUE = 7; }}\n"
        ));
        assign_source_roots(
            &mut fx,
            &[("/app/src/main/java", base_db::SourceRootKind::Main)],
        );
        let actions = add_package_actions(&fx, crate::WindowScope::All);
        assert!(
            !actions.iter().any(|a| a.id == "add_package"),
            "{moved}: {actions:?}"
        );
    }
}

#[test]
fn assist_add_package_refuses_package_private_clients_and_destination_collisions() {
    for (moved, other) in [
        (
            "class Moved {}",
            "//- /app/src/main/java/User.java\nclass User { Moved value; }",
        ),
        (
            "public class Moved {}",
            "//- /app/src/main/java/newpkg/Other.java\npackage newpkg; class Moved {}",
        ),
    ] {
        let mut fx = fixture(&format!(
            "//- /app/src/main/java/newpkg/Moved.java\n$0{moved}\n{other}\n"
        ));
        assign_source_roots(
            &mut fx,
            &[("/app/src/main/java", base_db::SourceRootKind::Main)],
        );
        let actions = add_package_actions(&fx, crate::WindowScope::All);
        assert!(
            !actions.iter().any(|a| a.id == "add_package"),
            "{other}: {actions:?}"
        );
    }
}

#[test]
fn assist_add_package_refuses_compact_source_files() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/newpkg/Main.java
$0void main() {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let actions = add_package_actions(&fx, crate::WindowScope::All);
    assert!(
        !actions.iter().any(|a| a.id == "add_package"),
        "{actions:?}"
    );
}

#[test]
fn assist_add_package_only_edits_the_request_window() {
    use base_db::{ScopeContents, WindowFiles, WindowProject};
    use std::sync::Arc;
    let mut fx = fixture(
        r#"
//- /app/src/main/java/newpkg/Moved.java
$0public class Moved {}
//- /app/src/main/java/User.java
class User { Moved value; }
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let (_, file_id, _) = fx.position();
    let scope = ScopeContents::builder(
        Arc::new(WindowProject::default()),
        Arc::new(WindowFiles {
            open: [file_id].into_iter().collect(),
            ..WindowFiles::default()
        }),
    )
    .new(&fx.db);
    let actions = add_package_actions(&fx, crate::WindowScope::Window(scope));
    let action = actions.iter().find(|a| a.id == "add_package").unwrap();
    let edited: Vec<_> = action.change.edits.iter().map(|(file, _)| *file).collect();
    assert_eq!(edited, [file_id]);
}

#[test]
fn record_reserved_component_names() {
    let fx = fixture("record Point(int $0x) { int read() { return x(); } }\n");
    for name in [
        "clone",
        "finalize",
        "getClass",
        "hashCode",
        "notify",
        "notifyAll",
        "toString",
        "wait",
    ] {
        let err = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), name)
            .unwrap_err();
        assert!(err.contains(name), "{err}");
    }
    for (src, name, expected) in [
        (
            "record P(int $0x) {}\n",
            "equals",
            "record P(int equals) {}\n",
        ),
        (
            "record P() { static int $0x; }\n",
            "hashCode",
            "record P() { static int hashCode; }\n",
        ),
        ("class P { int $0x; }\n", "wait", "class P { int wait; }\n"),
    ] {
        let fx = fixture(src);
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), name).unwrap();
        assert_eq!(apply_change(&fx, &change)[0].1, expected);
    }
}

#[test]
fn rename_local_variable() {
    let fx = fixture("class Main {\n    int f() {\n        int co$0unt = 1;\n        count++;\n        return count;\n    }\n}\n");
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "total").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert_eq!(text, "class Main {\n    int f() {\n        int total = 1;\n        total++;\n        return total;\n    }\n}\n");
}

#[test]
fn record_static_accessor_collision() {
    let fx = fixture("record Point(int $0x) { public static int y() { return 99; } }\n");
    let err =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y").unwrap_err();
    assert!(err.contains("y()"), "{err}");
    for (src, expected) in [
        (
            "record P(int $0x) { static int y(int n) { return n; } }\n",
            "record P(int y) { static int y(int n) { return n; } }\n",
        ),
        (
            "record P() { static int $0x; static int y() { return 1; } }\n",
            "record P() { static int y; static int y() { return 1; } }\n",
        ),
    ] {
        let fx = fixture(src);
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y").unwrap();
        assert_eq!(apply_change(&fx, &change)[0].1, expected);
    }
}

#[test]
fn rename_field_qualifies_captured_references_in_other_files() {
    let fx = fixture(
        r#"
//- /base/Base.java
package base;
public class Base {
    protected static int co$0unt;
    protected int size;
}
//- /app/Imported.java
package app;
import static base.Base.count;
class Imported { int f(int n) { return count + n; } int g() { return count; } }
//- /app/Sub.java
package app;
class Sub extends base.Base { int f(int n) { return count + n; } int g() { return count; } }
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "n").unwrap();
    let files = apply_change(&fx, &change);
    assert!(
        files[0].1.contains("import static base.Base.n;"),
        "{files:?}"
    );
    assert!(files[0]
        .1
        .contains("{ return base.Base.n + n; } int g() { return n; }"));
    assert!(files[1]
        .1
        .contains("{ return Sub.n + n; } int g() { return n; }"));
}

#[test]
fn rename_field_rejects_capture_it_cannot_qualify() {
    // `Mid.n` hides the renamed field in `Sub`: neither `this.n` nor `super.n` reaches it
    let fx = fixture(
        r#"
class Base { int co$0unt; }
class Mid extends Base { int n; }
class Sub extends Mid { int f() { return count + n; } }
"#,
    );
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "n").is_err());
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "m").is_ok());
}

#[test]
fn record_explicit_accessor_renames_body_and_calls() {
    let fx = fixture(
        r#"//- /Point.java
record Point(int $0x) {
    public int x() { return x + 1; }
    int x(int n) { return x() + n; }
}
//- /Use.java
class Use { int read(Point p) { return p.x() + p.x(2); } }
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y").unwrap();
    assert_eq!(apply_change(&fx, &change), vec![
        ("/Point.java".to_owned(), "record Point(int y) {\n    public int y() { return y + 1; }\n    int x(int n) { return y() + n; }\n}\n".to_owned()),
        ("/Use.java".to_owned(), "class Use { int read(Point p) { return p.y() + p.x(2); } }\n".to_owned()),
    ]);
}

#[test]
fn record_explicit_accessor_protects_dispatch() {
    for contract in ["int x();", "default int y() { return 2; }"] {
        let fx = fixture(&format!("interface I {{ {contract} }}\nrecord Point(int $0x) implements I {{ public int x() {{ return x + 1; }} }}\n"));
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y").is_err(),
            "{contract}"
        );
    }
}

#[test]
fn rename_method_updates_overrides_and_callers() {
    let fx = fixture(
        r#"
//- /Shape.java
interface Shape { double ar$0ea(); }
//- /Circle.java
class Circle implements Shape { public double area() { return 1; } }
//- /Main.java
class Main { double f(Shape s, Circle c) { return s.area() + c.area(); } }
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "size").unwrap();
    let files = apply_change(&fx, &change);
    assert_eq!(files.len(), 3);
    assert!(
        files.iter().all(|(_, text)| !text.contains("area")),
        "{files:?}"
    );
    assert!(files[0].1.contains("public double size()"));
    assert!(files[1].1.contains("s.size() + c.size()"));
}

#[test]
fn rename_record_component_renames_canonical_constructor_params() {
    let main = "//- /Main.java\nclass Main { int f(Point p) { return p.x(); } }\n";
    let compact = "record Point(int $0x, int y) {\n    Point { if (x < 0) throw new IllegalArgumentException(); }\n    int sum() { return x + y(); }\n}\n";
    let explicit = "record Point(int $0x, int y) {\n    Point(int x, int y) { this.x = x; this.y = y; }\n    int sum() { return x + y(); }\n}\n";
    let main_renamed = "class Main { int f(Point p) { return p.px(); } }\n";
    // 从组件上改名，和从构造器的形参上改名，结果一样
    let cases = [
        (compact.to_owned(), "if (px < 0)"),
        (
            compact.replace("$0x", "x").replace("(x <", "($0x <"),
            "if (px < 0)",
        ),
        (explicit.to_owned(), "Point(int px, int y) { this.px = px;"),
        (
            explicit
                .replace("$0x", "x")
                .replace("(int x, int y) {", "(int $0x, int y) {"),
            "Point(int px, int y) { this.px = px;",
        ),
    ];
    for (point, ctor) in cases {
        let src = format!("//- /Point.java\n{point}{main}");
        let fx = fixture(&src);
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px").unwrap();
        let files = apply_change(&fx, &change);
        assert_eq!(files.len(), 2, "{src}");
        assert_eq!(files[0].1, main_renamed, "{src}");
        let point = &files[1].1;
        assert!(
            point.starts_with("record Point(int px, int y) {")
                && point.contains(ctor)
                && point.contains("return px + y();")
                && !point.contains(" x"),
            "{point}"
        );
    }
}

/// 新名字和规范构造器里已有的局部变量撞名：拒绝（从组件或从构造器形参开始都一样）。
#[test]
fn rename_record_component_rejects_conflict_in_canonical_constructor() {
    let compact = "record Point(int $0x) {\n    Point { int px = 1; if (x < px) throw new IllegalArgumentException(); }\n}\n";
    let explicit =
        "record Point(int $0x) {\n    Point(int x) { int px = 1; this.x = x + px; }\n}\n";
    for src in [
        compact.to_owned(),
        compact.replace("$0x", "x").replace("(x <", "($0x <"),
        explicit.to_owned(),
        explicit.replace("$0x", "x").replace("(int x)", "(int $0x)"),
    ] {
        let fx = fixture(&src);
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px").is_err(),
            "{src}"
        );
    }
}

/// A new name that collides with an existing zero-parameter method whose return
/// type differs from the component makes the implicit accessor invalid: refuse.
/// 即使返回类型相同，已有的实例方法也不能接管组件访问器。
#[test]
fn rename_record_component_rejects_incompatible_accessor() {
    let fx = fixture("record Point(int $0x) {\n    String y() { return \"\"; }\n}\n");
    let err = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y")
        .expect_err("conflict with an existing accessor");
    assert!(err.contains("y"), "{err}");

    for visibility in ["", "public ", "private "] {
        let fx = fixture(&format!("record Point(int $0x) {{ {visibility}int y() {{ return 99; }} int read() {{ return x(); }} }}\n"));
        let err =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y").unwrap_err();
        assert!(err.contains("y()"), "{err}");
    }
    let fx = fixture(
        "record Point(int $0x) { int y(int n) { return n; } int read() { return x(); } }\n",
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "y").unwrap();
    assert_eq!(
        apply_change(&fx, &change)[0].1,
        "record Point(int y) { int y(int n) { return n; } int read() { return y(); } }\n"
    );
}

#[test]
fn escaped_pairs_rename_across_files() {
    for spelling in [r"\uD801\uDC00value", r"\uuD801\uuDC00v\u0061lue"] {
        let fx = fixture(&format!("//- /A.java\nclass A {{ static int $0𐐀value; }}\n//- /B.java\nclass B {{ int read() {{ return A.{spelling}; }} }}\n"));
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "price").unwrap();
        assert_eq!(
            apply_change(&fx, &change),
            vec![
                (
                    "/A.java".to_owned(),
                    "class A { static int price; }\n".to_owned()
                ),
                (
                    "/B.java".to_owned(),
                    "class B { int read() { return A.price; } }\n".to_owned()
                ),
            ],
            "{spelling}"
        );
    }
}

/// Renaming a type parameter to a name already present in the same parameter list
/// is refused; renaming to a free name still works.
#[test]
fn rename_type_param_rejects_duplicate_in_the_same_list() {
    let fx = fixture("class C<T, $0U> { U field; }\n");
    let err = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "T")
        .expect_err("duplicate type parameter");
    assert!(err.contains("T"), "{err}");

    let fx = fixture("class C<T, $0U> { U field; }\n");
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "V").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert!(text.contains("class C<T, V>"), "{text}");
    assert!(text.contains("V field;"), "{text}");
}

/// A duplicate inside a method's own type-parameter list is refused as well.
#[test]
fn rename_method_type_param_rejects_duplicate_in_the_same_list() {
    let fx = fixture("class C {\n    <T, $0U> void f(U u) { System.out.println(u); }\n}\n");
    let err = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "T")
        .expect_err("duplicate type parameter");
    assert!(err.contains("T"), "{err}");
}

/// 构造器里局部类、匿名类的方法形参和新名字同名，但类体里没用到被改名的组件：是合法的遮蔽，
/// 照常改名（局部类自己的 `px` 不动）；类体里用到了组件（改名后会被捕获）、或者 lambda 形参
/// 同名（同一个作用域）时拒绝。
#[test]
fn rename_record_component_with_nested_class_shadowing() {
    let local_class = "record Point(int $0x) {\n    Point { class C { int f(int px) { return px; } } if (new C().f(1) < x) throw new IllegalArgumentException(); }\n}\n";
    let anonymous = "interface Op { int apply(int v); }\nrecord Point(int $0x) {\n    Point { Op op = new Op() { public int apply(int px) { return px; } }; if (op.apply(1) < x) throw new IllegalArgumentException(); }\n}\n";
    for src in [local_class, anonymous] {
        let fx = fixture(src);
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px").unwrap();
        let text = &apply_change(&fx, &change)[0].1;
        assert!(
            text.contains("record Point(int px)")
                && text.contains("(int px) { return px; }")
                && text.contains("< px) throw"),
            "{text}"
        );
    }
    let capture =
        "record Point(int $0x) {\n    Point { class C { int f(int px) { return x - px; } } }\n}\n";
    let lambda = "interface Op { int apply(int v); }\nrecord Point(int $0x) {\n    Point { Op op = px -> px + 1; }\n}\n";
    // 起点在匿名类里：和 `main` 一样，方法体里有同名的局部符号就拒绝
    let outer_used = "class Main { static void use(int v) {} void f() { int px = 1; Runnable r = new Runnable() { public void run() { int $0x = 2; use(px + x); } }; } }\n";
    for src in [capture, lambda, outer_used] {
        let fx = fixture(src);
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px").is_err(),
            "{src}"
        );
    }
}

/// 改名不能让局部类、匿名类里的符号换了绑定：内层的局部符号改成外层构造器形参的名字、
/// 组件改成局部类字段的名字都拒绝；局部类只在别处（lambda 里、更深一层的类里）有同名形参时照常改名。
#[test]
fn rename_keeps_bindings_across_nested_classes() {
    let op = "interface Op { int get(); }\n";
    let refused = [
        "record Point(int px) { static int observed; Point { class C { int f() { int $0y = 1; return px + y; } } observed = new C().f(); } }\n",
        "record Point(int px) { static int observed; Point { class C { int f(int $0y) { return px + y; } } observed = new C().f(1); } }\n",
        "record Point(int px) { static int observed; Point { Op op = new Op() { public int get() { int $0y = 1; return px + y; } }; observed = op.get(); } }\n",
        "record Point(int $0x) { static int observed; Point { class C { int px = 5; int f() { return x + px; } } observed = new C().f(); } }\n",
        "record Point(int $0x) { static int observed; Point { class C { int f(int px) { return px; } int g() { return x; } } C c = new C(); observed = c.f(1) + c.g(); } }\n",
    ];
    for src in refused {
        let fx = fixture(&format!("{op}{src}"));
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px").is_err(),
            "{src}"
        );
    }
    let allowed = [
        ("record Point(int $0x) { static int observed; Point { Op op = () -> { class C { int f(int px) { return px; } } return x + new C().f(1); }; observed = op.get(); } }\n", "return px + new C().f(1)"),
        ("record Point(int $0x) { static int observed; Point { class C { class D { int f(int px) { return px; } } int g() { return x + new D().f(1); } } observed = new C().g(); } }\n", "return px + new D().f(1)"),
    ];
    // 内层的局部符号、形参遮蔽的是自己所在类的字段：照常改名
    let own_field = [
        ("record Point(int x) { static int observed; Point { class C { int px = 5; int f() { int $0y = 1; return y; } } C c = new C(); observed = c.f() + c.px; } }\n", "int px = 1; return px;"),
        ("record Point(int x) { static int observed; Point { Fn op = new Fn() { int px = 5; public int apply(int $0y) { return y + 1; } }; observed = op.apply(1); } }\n", "apply(int px) { return px + 1; }"),
    ];
    for (src, expected) in own_field {
        let fx = fixture(&format!("{op}interface Fn {{ int apply(int v); }}\n{src}"));
        let change = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let text = &apply_change(&fx, &change)[0].1;
        assert!(
            text.contains(expected) && text.contains("int px = 5;"),
            "{text}"
        );
    }
    for (src, expected) in allowed {
        let fx = fixture(&format!("{op}{src}"));
        let change = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "px")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let text = &apply_change(&fx, &change)[0].1;
        assert!(
            text.contains(expected) && text.contains("int f(int px) { return px; }"),
            "{text}"
        );
    }
}

#[test]
fn rename_implementation_renames_sibling_implementations() {
    let fx = fixture(
        r#"
//- /I.java
interface I { String m(int a); }
//- /X.java
class X implements I { public String m$0(int a) { return "x"; } }
//- /Y.java
class Y implements I { public String m(int a) { return "y"; } }
//- /Z.java
abstract class Z implements I { }
//- /W.java
class W extends Z { public String m(int a) { return "w"; } }
//- /Main.java
class Main {
    enum E implements I { A { public String m(int a) { return "a"; } } }
    I anon = new I() { public String m(int a) { return "n"; } };
    String f(Y y, W w) { return y.m(1) + w.m(2); }
}
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm").unwrap();
    let files = apply_change(&fx, &change);
    assert_eq!(files.len(), 5, "{files:?}");
    assert!(
        files
            .iter()
            .all(|(_, text)| !text.contains(" m(") && !text.contains(".m(")),
        "{files:?}"
    );
}

/// 泛型父方法按子类看到的类型实参代换后才比较：`I<String>` 的 `m(T)` 是 `m(String)`，
/// 同类里的 `m(Integer)` 只是重载，它和它的调用都不改；已有的 `mm(Integer)` 也不冲突。
#[test]
fn rename_override_of_generic_method_keeps_other_overloads() {
    let src = r#"
//- /I.java
interface I<T> { String m(T t); }
//- /X.java
class X implements I<String> {
    public String m$0(String s) { return "impl"; }
    public String m(Integer i) { return "overload"; }
    public String mm(Integer i) { return "existing"; }
}
//- /Main.java
class Main { String f(I<String> i, X x) { return i.m("x") + x.m(1) + x.mm(1); } }
"#;
    let fx = fixture(src);
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm").unwrap();
    let files = apply_change(&fx, &change);
    assert_eq!(
        files,
        [
            ("/I.java".to_owned(), "interface I<T> { String mm(T t); }\n".to_owned()),
            (
                "/Main.java".to_owned(),
                "class Main { String f(I<String> i, X x) { return i.mm(\"x\") + x.m(1) + x.mm(1); } }\n"
                    .to_owned()
            ),
            (
                "/X.java".to_owned(),
                "class X implements I<String> {\n    public String mm(String s) { return \"impl\"; }\n    public String m(Integer i) { return \"overload\"; }\n    public String mm(Integer i) { return \"existing\"; }\n}\n"
                    .to_owned()
            ),
        ]
    );
}

#[test]
fn java_identifiers_rename_across_files() {
    for spelling in [r"v\u200Calue", r"va‌lu\u0065\u200C"] {
        let fx = fixture(&format!("//- /A.java\nclass A {{ static int $0value; }}\n//- /B.java\nclass B {{ int read() {{ return A.{spelling}; }} }}\n"));
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "price").unwrap();
        assert_eq!(
            apply_change(&fx, &change),
            vec![
                (
                    "/A.java".to_owned(),
                    "class A { static int price; }\n".to_owned()
                ),
                (
                    "/B.java".to_owned(),
                    "class B { int read() { return A.price; } }\n".to_owned()
                ),
            ],
            "{spelling}"
        );
    }
}

/// 覆写族里别的成员所在的类已经有同签名的新名字方法：拒绝，而不是生成编译不过的修改。
#[test]
fn rename_override_rejects_conflict_in_sibling() {
    let fx = fixture(
        r#"
//- /I.java
interface I { String m(int a); }
//- /X.java
class X implements I { public String m$0(int a) { return "x"; } }
//- /Y.java
class Y implements I { public String m(int a) { return "y"; } public String mm(int a) { return "o"; } }
"#,
    );
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm").is_err());
}

#[test]
fn rename_rejects_new_inherited_method_relationships() {
    for src in [
        // An ancestor's final method cannot be overridden after renaming.
        "class A { final void target(String s) {} } class B extends A { void old$0(String s) {} }",
        // Generic supertype substitution must be applied in both directions.
        "class A<T> { final void target(T t) {} } class B extends A<String> { void old$0(String s) {} }",
        "class A<T> { public void old$0(T t) {} } class B extends A<String> { private void target(String s) {} }",
        // A static method cannot be overridden by an instance method.
        "class A { static void target(int n) {} } class B extends A { void old$0(int n) {} }",
        // Even a legal override would silently change dispatch for existing calls.
        "class A { int target(int n) { return 1; } } class B extends A { int old$0(int n) { return 2; } }",
        // Check descendants of every member in the original override family.
        "interface I { void old$0(String s); } class A implements I { public void old(String s) {} } class B extends A { private void target(String s) {} }",
    ] {
        let fx = fixture(src);
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "target").is_err(),
            "{src}"
        );
    }
}

#[test]
fn rename_keeps_unrelated_inherited_overloads_and_private_methods() {
    for src in [
        "class A { void target(int n) {} } class B extends A { void old$0(String s) {} }",
        "class A { private void target(int n) {} } class B extends A { void old$0(int n) {} }",
        r#"
//- /a/A.java
package a;
public class A { void target(int n) {} }
//- /b/B.java
package b;
class B extends a.A { void old$0(int n) {} }
"#,
        "class A { <T extends Number> void target(T t) {} } class B extends A { <T extends CharSequence> void old$0(T t) {} }",
    ] {
        let fx = fixture(src);
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "target").is_ok(),
            "{src}"
        );
    }
}

/// 泛型方法的类型参数上界不同就不是覆写（JLS §8.4.4）：兄弟实现里这样的同名重载不跟着改；
/// 上界相同的泛型覆写照常改名。
#[test]
fn rename_override_compares_method_type_param_bounds() {
    let fx = fixture(
        r#"
//- /I.java
interface I { <T extends Number> String m(T n); }
//- /X.java
class X implements I { public String m$0(Number n) { return "x"; } }
//- /Y.java
class Y implements I {
    public <T extends Number> String m(T n) { return "y"; }
    public <T extends CharSequence> String m(T s) { return "other"; }
}
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm").unwrap();
    let changed = apply_change(&fx, &change);
    let y = &changed
        .iter()
        .find(|(path, _)| path == "/Y.java")
        .unwrap()
        .1;
    assert!(
        y.contains("<T extends Number> String mm(T n)")
            && y.contains("<T extends CharSequence> String m(T s)"),
        "{y}"
    );

    let fx = fixture(
        r#"
//- /I.java
interface I { <T extends Number> String m(T n); }
//- /X.java
class X implements I { public <T extends Number> String m$0(T n) { return "x"; } }
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm").unwrap();
    let changed = apply_change(&fx, &change);
    assert!(
        changed.iter().all(|(_, text)| text.contains(" mm(T n)")),
        "{changed:?}"
    );
    assert_eq!(changed.len(), 2);
}

/// 兄弟实现的形参类型解析不出来，判断不了它是不是同一族：不拒绝，按原来的做法处理。
#[test]
fn rename_override_falls_back_for_undecidable_sibling() {
    let fx = fixture(
        r#"
//- /I.java
interface I { String m(int a); }
//- /X.java
class X implements I { public String m$0(int a) { return "x"; } }
//- /Y.java
abstract class Y implements I { public String m(Missing a) { return "y"; } }
"#,
    );
    // 判断不了的兄弟方法按原来的做法处理，不拒绝
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm").unwrap();
    let changed = apply_change(&fx, &change);
    assert!(changed
        .iter()
        .any(|(path, text)| path == "/X.java" && text.contains("mm(int a)")));
    assert!(changed
        .iter()
        .any(|(path, text)| path == "/I.java" && text.contains("mm(int a)")));

    // 形参解析不出来，但没有同名同参数个数、可能和它构成覆写的方法：照常改名
    for src in [
        "//- /A.java\nclass A { void m$0(Missing x) {} void use() { m(null); } }\n",
        "//- /A.java\nclass A { void m$0(Missing x) {} }\n//- /B.java\nclass B extends A { void m(Missing a, int b) {} }\n",
    ] {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let a = &apply_change(&fx, &change)
            .into_iter()
            .find(|(path, _)| path == "/A.java")
            .unwrap()
            .1;
        assert!(a.contains("void mm(Missing x)"), "{a}");
    }
}

/// 上界等价但写法不同（次序不同、`T` 与 `T extends Object`）、或者形参有解析不出来的类型
/// 但另一个确定的形参就排除了覆写：都照常改名，和原来一样改到接口方法和调用。
#[test]
fn rename_override_does_not_refuse_undecidable_matches() {
    let cases = [
        "//- /I.java\ninterface A {}\ninterface B<T> {}\nclass N {}\ninterface I { <T extends N & B<T> & A> String m(T val); }\n//- /X.java\nclass X implements I { public <U extends N & A & B<U>> String m$0(U val) { return \"x\"; } String use(I i) { return i.m(null); } }\n",
        "//- /I.java\ninterface I { <T> String m(T val); }\n//- /X.java\nclass X implements I { public <U extends Object> String m$0(U val) { return \"x\"; } String use(I i) { return i.m(null); } }\n",
        "//- /I.java\ninterface I { String m(int a, int b); }\n//- /X.java\nclass X implements I { public String m$0(int a, int b) { return \"x\"; } String use(I i) { return i.m(1, 2); } }\n//- /Y.java\nclass Y extends X { public String m(Missing dep, String text) { return \"other\"; } }\n",
    ];
    for src in cases {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let changed = apply_change(&fx, &change);
        let text = |file: &str| {
            changed
                .iter()
                .find(|(path, _)| path == file)
                .map(|(_, t)| t.clone())
                .unwrap_or_default()
        };
        assert!(text("/I.java").contains(" mm("), "{src}\n{changed:?}");
        assert!(text("/X.java").contains("i.mm("), "{src}\n{changed:?}");
        assert!(!text("/Y.java").contains("mm("), "{src}\n{changed:?}");
    }
}

/// 实现和接口的方法写法不同、签名却相同的三种情况：跳转到实现、找引用和重命名都要认出来。
#[test]
fn override_family_follows_declared_bounds_and_raw_supertypes() {
    let cases = [
        (
            "`C<?>` is `C<? extends the declared bound>`",
            r#"
//- /I.java
class C<T extends Number> {}
interface I { void run$0(C<? extends Number> c); }
//- /X.java
class X implements I { public void run(C<?> c) {} }
//- /Main.java
class Main { void f(X x, C<?> c) { x.run(c); } }
"#,
        ),
        (
            "raw subinterface with a narrower bound",
            r#"
//- /I.java
interface F<V> {}
interface P<V> extends F<V> {}
interface I<T extends F<?>> { void run$0(T t); }
interface J<T extends P<?>> extends I<T> {}
//- /X.java
class X implements J { public void run(F f) {} }
//- /Main.java
class Main { void f(X x, F c) { x.run(c); } }
"#,
        ),
        (
            "bounds of a generic method in another order",
            r#"
//- /I.java
interface A {}
interface B<T> {}
interface I { <T extends A & B<T>> void run$0(T t); }
//- /X.java
class X implements I { public <U extends B<U> & A> void run(U u) {} }
//- /Main.java
class Main { <Q extends A & B<Q>> void f(X x, Q c) { x.run(c); } }
"#,
        ),
    ];
    for (name, src) in cases {
        let fx = fixture(src);
        let implementations =
            navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx))
                .map_or(0, |result| result.info.len());
        assert_eq!(implementations, 1, "{name}");
        let refs = references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false)
            .unwrap_or_default();
        assert_eq!(refs.len(), 1, "{name}: {refs:?}");
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "go").unwrap();
        let changed = apply_change(&fx, &change);
        assert_eq!(changed.len(), 3, "{name}: {changed:?}");
        assert!(
            changed.iter().all(|(_, text)| !text.contains("run(")),
            "{name}: {changed:?}"
        );
    }
}

/// 内部类继承外层类、类型实参里又提到外层类的类型参数：上界仍然相同，改名要一起改。
#[test]
fn rename_follows_bounds_that_mention_the_enclosing_type_parameter() {
    let fx = fixture(
        r#"
//- /Node.java
import java.util.List;
class Node<T> {
    <U extends T> U pick$0(U u) { return u; }
    class Same extends Node<T> { @Override <U extends T> U pick(U u) { return u; } }
    class Wrapped extends Node<List<T>> { @Override <U extends List<T>> U pick(U u) { return u; } }
}
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "go").unwrap();
    let changed = apply_change(&fx, &change);
    assert_eq!(changed[0].1.matches("go(").count(), 3, "{changed:?}");
}

/// 经由原始类型继承时逐级覆写：实现列表要沿着覆写链追到最下面。
#[test]
fn goto_implementation_through_a_raw_superclass() {
    let fx = fixture(
        r#"
//- /Handler.java
abstract class Handler<T> { abstract void handle$0(T t); }
abstract class StringHandler extends Handler<String> {}
class Named<N> extends StringHandler { void handle(String s) {} }
class Leaf extends Named { @Override void handle(String s) {} }
"#,
    );
    let found =
        navigation::goto_implementation(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(found.info.len(), 2, "{:?}", found.info);
}

/// 类型参数的上界不同就不是覆写：改名只动自己。
#[test]
fn rename_keeps_a_method_with_other_type_parameter_bounds() {
    let fx = fixture(
        r#"
//- /P.java
class P { public <T extends Number> void run$0(T t) {} }
//- /X.java
class X extends P { private <T extends Integer> void run(T t) {} void f() { run(1); } }
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "go").unwrap();
    let changed = apply_change(&fx, &change);
    assert_eq!(changed.len(), 1, "{changed:?}");
}

/// 覆写关系按父类型的类型实参、方法的类型参数、擦除、数组元素类型和包访问权限判断：只是同名的
/// 重载（以及对它们的调用）不跟着改名，静态方法的隐藏不算覆写。每一例改名之后 javac 都能编译。
#[test]
fn rename_override_family_follows_jls_overriding() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "method-level type parameter, override by erasure",
            r#"
//- /I.java
interface I { <T> String m(T t); }
//- /X.java
class X implements I {
    public String m$0(Object t) { return "impl"; }
    public String m(Integer i) { return "overload"; }
    public String mm(Integer i) { return "existing"; }
}
//- /Main.java
class Main { String f(I i, X x) { return i.m("x") + x.m(1) + x.mm(1); } }
"#,
            &[
                "<T> String mm(T t)",
                "String mm(Object t)",
                "String m(Integer i)",
                r#"i.mm("x") + x.m(1) + x.mm(1)"#,
            ],
        ),
        (
            "class type parameter not yet substituted",
            r#"
//- /I.java
interface I<T> { String m(T t); }
//- /A.java
class A<T> implements I<T> {
    public String m(T t) { return "base"; }
    public String m(Integer i) { return "overload"; }
}
//- /X.java
class X extends A<String> { public String m$0(String s) { return "impl"; } }
//- /Main.java
class Main { String f(I<String> i, X x) { return i.m("hello") + x.m(1); } }
"#,
            &[
                "interface I<T> { String mm(T t); }",
                r#"String mm(T t) { return "base"; }"#,
                "String m(Integer i)",
                r#"String mm(String s) { return "impl"; }"#,
                r#"i.mm("hello") + x.m(1)"#,
            ],
        ),
        (
            "array element types",
            r#"
//- /I.java
interface I<T> { String m(T t); }
//- /X.java
class X implements I<String[]> { public String m$0(String[] s) { return "x"; } }
//- /Y.java
class Y implements I<String[]> {
    public String m(String[] s) { return "y"; }
    public String m(Integer[] i) { return "other"; }
}
//- /Main.java
class Main { String f(Y y) { return y.m(new String[0]) + y.m(new Integer[0]); } }
"#,
            &[
                r#"public String mm(String[] s) { return "y"; }"#,
                r#"public String m(Integer[] i) { return "other"; }"#,
                "y.mm(new String[0]) + y.m(new Integer[0])",
            ],
        ),
        (
            "package-private method is not inherited in another package",
            r#"
//- /a/A.java
package a; public class A { String m(int v) { return "a"; } }
//- /a/X.java
package a; public class X extends A { public String m$0(int v) { return "x"; } }
//- /b/Y.java
package b; public class Y extends a.A { public String m(int v) { return "unrelated"; } }
//- /Main.java
class Main { String f(a.X x, b.Y y) { return x.m(1) + y.m(2); } }
"#,
            &[
                r#"String mm(int v) { return "a"; }"#,
                r#"public String mm(int v) { return "x"; }"#,
                r#"public String m(int v) { return "unrelated"; }"#,
                "x.mm(1) + y.m(2)",
            ],
        ),
        (
            "siblings with different type arguments",
            r#"
//- /I.java
interface I<T> { String m(T t); }
//- /A.java
abstract class A<T> implements I<T> {}
//- /X.java
class X extends A<String> {
    public String m$0(String s) { return "x"; }
    public String m(Integer i) { return "not override"; }
}
//- /Y.java
class Y extends A<Integer> {
    public String m(Integer i) { return "y"; }
    public String m(String s) { return "not override"; }
}
//- /Main.java
class Main { String f(X x, Y y) { return x.m(2) + y.m("z"); } }
"#,
            &[
                r#"public String mm(String s) { return "x"; }"#,
                r#"public String m(Integer i) { return "not override"; }"#,
                r#"public String mm(Integer i) { return "y"; }"#,
                r#"public String m(String s) { return "not override"; }"#,
                r#"x.m(2) + y.m("z")"#,
            ],
        ),
        (
            "raw supertype",
            r#"
//- /I.java
interface I<T extends Number> { String m(T t); }
//- /X.java
class X implements I {
    public String m$0(Number n) { return "impl"; }
    public String m(String s) { return "overload"; }
    public String mm(String s) { return "existing"; }
}
"#,
            &[
                "String mm(T t);",
                "String mm(Number n)",
                "String m(String s)",
            ],
        ),
        (
            "static method hiding",
            r#"
//- /A.java
class A { static String m(int a) { return "a"; } }
//- /B.java
class B extends A { static String m$0(int a) { return "b"; } }
//- /Main.java
class Main { String f() { return A.m(1) + B.m(1); } }
"#,
            &[
                r#"class A { static String m(int a) { return "a"; } }"#,
                r#"static String mm(int a) { return "b"; }"#,
                "A.m(1) + B.mm(1)",
            ],
        ),
    ];
    for (what, src, expected) in cases {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "mm")
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        let changed = apply_change(&fx, &change);
        let all: String = fx
            .files
            .iter()
            .filter(|f| !f.path.starts_with("/minicore"))
            .map(|f| {
                changed
                    .iter()
                    .find(|(path, _)| *path == f.path)
                    .map_or_else(|| f.source.text(&fx.db).to_string(), |(_, t)| t.clone())
            })
            .collect();
        for part in *expected {
            assert!(all.contains(part), "{what}: missing `{part}` in\n{all}");
        }
    }
}

#[test]
fn java_identifiers_use_java_categories_for_rename_targets() {
    let fx = fixture("class Main { int $0price; int get() { return price; } }\n");
    for name in ["€price", "cafe\u{301}", "a‿b"] {
        let change =
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), name).unwrap();
        assert_eq!(
            apply_change(&fx, &change)[0].1,
            format!("class Main {{ int {name}; int get() {{ return {name}; }} }}\n")
        );
    }
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "x²").is_err());
}

#[test]
fn rename_class_renames_constructor_and_file() {
    let fx = fixture(
        r#"
//- /Point.java
public class Poi$0nt {
    Point() {}
    static Point origin() { return new Point(); }
}
"#,
    );
    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "Vec2").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert!(!text.contains("Point"), "{text}");
    assert!(
        text.contains("Vec2() {}") && text.contains("new Vec2()"),
        "{text}"
    );
    assert_eq!(
        change.file_renames,
        [(fx.file().file_id, "Vec2.java".to_owned())]
    );
}

#[test]
fn rename_rejects_overload_capture_and_ambiguity() {
    for src in [
        r#"class A { int old$0(String s) { return 1; } int target(Object o) { return 2; } int f() { return target("x"); } }"#,
        r#"class A { int old$0(Object o) { return 1; } int target(String s) { return 2; } int f() { return old("x"); } }"#,
        r#"class A { int old$0(String s) { return 1; } int target(Integer n) { return 2; } int f() { return target(null); } }"#,
        r#"class A { int old$0(String s) { return 1; } int target(Object o) { return 2; } } class B { int f(A a, String s) { return a.target(s); } }"#,
        r#"class A { int old$0(int n) { return 1; } int target(long n) { return 2; } int f() { return target(1); } }"#,
    ] {
        let fx = fixture(src);
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "target")
                .is_err(),
            "{src}"
        );
    }
}

#[test]
fn rename_keeps_overloads_with_unchanged_call_resolution() {
    for src in [
        r#"class A { int old$0(String s) { return 1; } int target(int n) { return 2; } int f() { return old("x") + target(1); } }"#,
        r#"class A { int old$0(Object o) { return 1; } int target(String s) { return 2; } int f() { return old(new Object()) + target("x"); } }"#,
        r#"class A { int old$0(Integer n) { return 1; } int target(long n) { return 2; } int f() { return target(1); } }"#,
    ] {
        let fx = fixture(src);
        assert!(
            crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "target").is_ok(),
            "{src}"
        );
    }
}

#[test]
fn rename_rejects_conflicts_and_bad_names() {
    let fx = fixture(
        "class Main {\n    void f() {\n        int a$0 = 1;\n        int b = 2;\n    }\n}\n",
    );
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "b").is_err());
    assert!(
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "class").is_err()
    );
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "1x").is_err());
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "c").is_ok());

    // 标准库（这里是 minicore）里的符号不在 fixture 的可改范围内，但它是源码，
    // 所以换成覆写关系来验证"不能改库里的方法"的那条路径不会误伤普通方法
    let fx = fixture("class Main { String na$0me() { return \"\"; } }");
    assert!(crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "title").is_ok());
}

#[test]
fn assist_add_import_for_unresolved_type() {
    let fx = fixture("package app;\n\nclass Main {\n    Array$0List<String> xs;\n}\n");
    let text = assist(&fx, "add_import").expect("应当提供导入");
    assert!(
        text.starts_with("package app;\n\nimport java.util.ArrayList;\n"),
        "{text}"
    );
}

/// 依赖里有一大堆同名的嵌套类（Bean Validation 每个约束注解都有个嵌套的 `List`）时，
/// `java.util.List` 仍然在导入建议里，并且排在最前。
#[test]
fn assist_add_import_keeps_jdk_class_among_many_same_named_classes() {
    let mut text = String::new();
    for i in 0..80 {
        text.push_str(&format!(
            "//- /v/C{i}.java\npackage v;\npublic @interface C{i} {{ @interface List {{ C{i}[] value(); }} }}\n"
        ));
    }
    text.push_str("//- /app/Main.java\npackage app;\n\nclass Main {\n    Li$0st<String> xs;\n}\n");
    let fx = fixture(&text);
    let text = assist(&fx, "add_import").expect("应当提供导入");
    assert!(
        text.starts_with("package app;\n\nimport java.util.List;\n"),
        "{text}"
    );
}

/// 光标处所有导入建议里的类名，按提供的顺序。
fn import_candidates(fx: &Fixture) -> Vec<String> {
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .filter(|a| a.id == "add_import")
        .map(|a| a.label.rsplit(' ').next().unwrap().to_owned())
        .collect()
}

/// 注解位置（`@Value`）只提供注解类型：Jackson 那些同名的嵌套 `Value` 不是注解，
/// 不能占满候选名额，把 Spring 的 `@Value` 挤掉。
#[test]
fn assist_add_import_on_annotation_offers_only_annotation_types() {
    let mut text = String::new();
    for i in 0..10 {
        text.push_str(&format!(
            "//- /jackson/C{i}.java\npackage com.fasterxml.jackson.annotation;\npublic class C{i} {{ public static class Value {{}} }}\n"
        ));
    }
    text.push_str(
        "//- /spring/Value.java\npackage org.springframework.beans.factory.annotation;\npublic @interface Value { String value() default \"\"; }\n",
    );
    text.push_str(
        "//- /app/Main.java\npackage app;\n\nclass Main {\n    @Val$0ue(\"${spring.data.redis.host}\")\n    String host;\n}\n",
    );
    let fx = fixture(&text);
    assert_eq!(
        import_candidates(&fx),
        ["org.springframework.beans.factory.annotation.Value"]
    );
    let text = assist(&fx, "add_import").expect("应当提供导入");
    assert!(
        text.contains("import org.springframework.beans.factory.annotation.Value;"),
        "{text}"
    );
}

/// 不是注解名的位置照旧提供所有同名类，不过滤。
#[test]
fn assist_add_import_outside_annotation_keeps_all_kinds() {
    let fx = fixture(
        "//- /a/Value.java\npackage a;\npublic class Value {}\n//- /b/Value.java\npackage b;\npublic @interface Value {}\n//- /app/Main.java\npackage app;\n\nclass Main {\n    Val$0ue v;\n}\n",
    );
    assert_eq!(import_candidates(&fx), ["a.Value", "b.Value"]);
}

/// 把 fixture 的文件（`loose` 除外）放进同一个模块，再列出 8 个以后接着列的导入。
fn more_import_candidates(
    text: &str,
    loose: &[&str],
    class_paths: base_db::ClassPaths,
) -> Vec<String> {
    use base_db::{salsa::Setter, workspace, FileEntry, FileKind, ModuleId, SourceRootKind};

    let mut fx = fixture(text);
    fx.set_language_level(21);
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for file in fx
        .files
        .iter()
        .filter(|f| !loose.contains(&f.path.as_str()))
    {
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(0)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    ws.set_files(&mut fx.db).to(std::sync::Arc::new(files));
    ws.set_class_paths(&mut fx.db)
        .to(std::sync::Arc::new(class_paths));
    let (_, file_id, offset) = fx.position();
    let range = TextRange::empty(offset);
    let assists = crate::assists::assists(
        &fx.db,
        crate::FileRange { file_id, range },
        crate::WindowScope::All,
    );
    let first = assists.iter().filter(|a| a.id == "add_import").count();
    assert!(first <= 8, "{first}");
    let more: Vec<String> = assists
        .iter()
        .filter(|a| a.id == crate::ADD_IMPORT_MORE)
        .map(|a| a.label.rsplit(' ').next().unwrap().to_owned())
        .collect();
    assert!(more.is_empty() || first == 8);
    more
}

/// 10 个同名的嵌套类排在最前面（包名大写），`main` 是光标所在的类。
fn crowded_by_nested(name: &str, main: &str) -> String {
    let mut text = String::new();
    for i in 0..10 {
        text.push_str(&format!(
            "//- /Api/C{i}.java\npackage Api;\npublic class C{i} {{ public static @interface {name} {{}} }}\n"
        ));
    }
    text.push_str("//- /app/Main.java\npackage app;\n\n");
    text.push_str(main);
    text
}

/// 同名的嵌套类占满前 8 个时，后面肯定能导入的顶层类接着列。
#[test]
fn assist_add_import_lists_top_level_classes_past_the_limit() {
    let field = crowded_by_nested("Message", "class Main {\n    Mess$0age m;\n}\n");
    let classes = r#"
//- /org/ai/Message.java
package org.ai;
public interface Message {}
//- /org/mail/Message.java
package org.mail;
public class Message {}
//- /org/hidden/Message.java
package org.hidden;
class Message {}
//- /z/Outer.java
package z;
public class Outer {}
//- /z/Outer/Message.java
package z.Outer;
public class Message {}
//- /testdata/Message.java
package testdata;
public class Message {}
//- /misnamed/Other.java
package misnamed;
public class Message {}
//- /accents/Message.java
package a²;
public class Message {}
"#;
    let more = |text: &str| {
        let text = format!("{text}{classes}");
        more_import_candidates(&text, &["/testdata/Message.java"], Default::default())
    };
    let expected = ["org.ai.Message", "org.mail.Message"];
    assert_eq!(more(&field), expected);
    // 没有包的类不能导入（只有写在表达式里时才是没解析的名字）
    let call = field.replace("Mess$0age m;", "Object m = Mess$0age.of();");
    let call = format!("//- /Message.java\npublic class Message {{}}\n{call}");
    assert_eq!(more(&call), expected);
    // 要的是值，不是类型
    let value = field.replace("Mess$0age m;", "Object m = Mess$0age;");
    assert!(more(&value).is_empty());
    // 有 `module-info.java`（没写完的也算）时，模块不一定读得到
    for declaration in ["", "module ", "module app {}"] {
        let text = format!("//- /module-info.java\n{declaration}\n{field}");
        assert!(more(&text).is_empty(), "{declaration}");
    }
    // 光标所在的文件不属于工程
    let text = format!("{field}{classes}");
    assert!(more_import_candidates(&text, &["/app/Main.java"], Default::default()).is_empty());

    // 注解位置只列注解类型
    let annotation = crowded_by_nested("Message", "@Mess$0age\nclass Main {}\n");
    let text = format!(
        "{annotation}//- /org/ai/Message.java\npackage org.ai;\npublic @interface Message {{}}\n//- /org/mail/Message.java\npackage org.mail;\npublic class Message {{}}\n"
    );
    assert_eq!(
        more_import_candidates(&text, &[], Default::default()),
        ["org.ai.Message"]
    );

    // 顶层类再多也有上限
    let mut many = field;
    for i in 10..70 {
        many.push_str(&format!(
            "//- /p{i}/Message.java\npackage p{i};\npublic class Message {{}}\n"
        ));
    }
    assert_eq!(
        more_import_candidates(&many, &[], Default::default()).len(),
        42
    );
}

/// 库里的类：名字写不进 import 的、jar 里路径和类名对不上的不列。JDK 的包里别处的类也不列。
#[test]
fn assist_add_import_lists_only_importable_library_classes() {
    use classfile::{ClassContainer, ClassPath};

    struct Jar(bool);
    impl ClassContainer for Jar {
        fn is_jdk(&self) -> bool {
            self.0
        }
        fn display_name(&self) -> String {
            "lib.jar".into()
        }
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("/nonexistent/lib.jar")
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
        fn class_summaries(&self) -> Vec<classfile::ClassSummary> {
            if self.0 {
                return vec![classfile::ClassSummary {
                    name: "sys/Jdk".into(),
                    access: 1,
                    super_name: None,
                    interfaces: Vec::new(),
                    at_own_path: true,
                }];
            }
            [
                ("BOOT-INF/classes/boot/Message", "boot/Message"),
                ("lang/enum/Message", "lang/enum/Message"),
                ("lang/_/Message", "lang/_/Message"),
                ("org/curator-test/Message", "org/curator-test/Message"),
                ("org/a²/Message", "org/a²/Message"),
                ("org/mail/Message", "org/mail/Message"),
                ("org/record/Message", "org/record/Message"),
                ("org/v/123ab/Message", "org/v/123ab/Message"),
            ]
            .map(|(entry, name)| classfile::ClassSummary {
                name: name.into(),
                access: 1,
                super_name: None,
                interfaces: Vec::new(),
                at_own_path: entry == name,
            })
            .into()
        }
    }
    let mut text = crowded_by_nested("Message", "class Main {\n    Mess$0age m;\n}\n");
    text.push_str("//- /sys/Message.java\npackage sys;\npublic class Message {}\n");
    let class_paths = base_db::ClassPaths::single(ClassPath::build(vec![
        std::sync::Arc::new(Jar(false)),
        std::sync::Arc::new(Jar(true)),
    ]));
    assert_eq!(
        more_import_candidates(&text, &[], class_paths),
        ["org.mail.Message", "org.record.Message"]
    );
}

/// 注解位置没有注解类型可导入时，仍然提供“新建注解”的兜底操作。
#[test]
fn assist_add_import_on_annotation_without_annotation_type_keeps_create_annotation() {
    let fx = fixture(
        "//- /jackson/JacksonInject.java\npackage com.fasterxml.jackson.annotation;\npublic class JacksonInject { public static class Value {} }\n//- /app/Main.java\npackage app;\n\nclass Main {\n    @Val$0ue(\"x\")\n    String host;\n}\n",
    );
    assert!(import_candidates(&fx).is_empty());
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let create = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .find(|a| a.id == "create_annotation")
        .expect("没有注解类型时应当提供新建注解");
    assert_eq!(create.change.file_creates.len(), 1);
    assert!(
        create.change.file_creates[0]
            .2
            .contains("public @interface Value"),
        "{:?}",
        create.change.file_creates
    );
}

/// 未解析的简单名限定了成员访问时，声明了这个静态成员的同名类排在最前；
/// 别的同名类仍然提供，纯类型用法和找不到成员时保持原来的顺序。
#[test]
fn assist_add_import_prefers_class_declaring_the_accessed_static_member() {
    let classes = r#"
//- /com/mysql/Schema.java
package com.mysql;
public class Schema { public static class Validation { public int level() { return 0; } } }
//- /jakarta/validation/Validation.java
package jakarta.validation;
public class Validation {
    public static Object buildDefaultValidatorFactory() { return null; }
    public static final int VERSION = 3;
    public static class Config {}
    public void instanceOnly() {}
}
//- /org/apache/el/Validation.java
package org.apache.el;
public class Validation { public static boolean isIdentifier(String s) { return true; } }
"#;
    let candidates = |body: &str| {
        let fx = fixture(&format!(
            "{classes}//- /app/Main.java\npackage app;\n\nclass Main {{\n{body}\n}}\n"
        ));
        import_candidates(&fx)
    };
    let original = [
        "com.mysql.Schema.Validation",
        "jakarta.validation.Validation",
        "org.apache.el.Validation",
    ];
    let jakarta_first = [
        "jakarta.validation.Validation",
        "com.mysql.Schema.Validation",
        "org.apache.el.Validation",
    ];
    // 静态方法、静态字段、成员类型
    for body in [
        "    Object f() { return Valid$0ation.buildDefaultValidatorFactory(); }",
        "    int f() { return Valid$0ation.VERSION; }",
        "    Object f() { return Valid$0ation.Config.class; }",
    ] {
        assert_eq!(candidates(body), jakarta_first, "{body}");
    }
    assert_eq!(
        candidates("    boolean f() { return Valid$0ation.isIdentifier(\"x\"); }"),
        [
            "org.apache.el.Validation",
            "com.mysql.Schema.Validation",
            "jakarta.validation.Validation",
        ]
    );
    // 实例方法、谁都没有的成员、纯类型用法：不提供额外的信号
    for body in [
        "    void f() { Valid$0ation.instanceOnly(); }",
        "    void f() { Valid$0ation.nothing(); }",
        "    Valid$0ation v;",
        "    void f(Valid$0ation v) { v.level(); }",
    ] {
        assert_eq!(candidates(body), original, "{body}");
    }
}

/// 只认 public 类自己声明的 public static 成员；有一个候选说不准（有父类型、导入名对应两个类）
/// 就整体保持原来的顺序。只在原来的前 8 个里调整，导入名相同的类只出现一次。
#[test]
fn assist_add_import_static_member_signal_respects_access_and_cap() {
    let candidates = |classes: &str, body: &str| {
        let fx = fixture(&format!(
            "{classes}//- /app/Main.java\npackage app;\n\nclass Main {{\n{body}\n}}\n"
        ));
        import_candidates(&fx)
    };
    // 父类的 private 实例字段不继承，接口常量继承；另一个候选的字段是 private 的
    let field = r#"
//- /a/Parent.java
package a;
class Parent { private int X; }
//- /a/I.java
package a;
interface I { int X = 1; }
//- /a/Probe.java
package a;
public class Probe extends Parent implements I {}
//- /b/Probe.java
package b;
public class Probe { private static int X; }
"#;
    assert_eq!(
        candidates(field, "    int f() { return Pro$0be.X; }"),
        ["a.Probe", "b.Probe"]
    );
    // 父类的泛型实例方法和静态重载代换后签名相同
    let generic = r#"
//- /a/Parent.java
package a;
public class Parent<T> { private void m(T t) {} public static void m(String t) {} }
//- /a/Probe.java
package a;
public class Probe extends Parent<String> {}
//- /b/Probe.java
package b;
public class Probe { private static void m(String t) {} }
"#;
    assert_eq!(
        candidates(generic, "    void f() { Pro$0be.m(\"x\"); }"),
        ["a.Probe", "b.Probe"]
    );
    // 继承来的静态方法合法，另一个候选的同名方法参数个数不对：不看父类型，所以照旧
    let inherited = r#"
//- /a/Base.java
package a;
public class Base { public static void m() {} }
//- /a/Probe.java
package a;
public class Probe extends Base {}
//- /b/Probe.java
package b;
public class Probe { public static void m(int x) {} }
"#;
    assert_eq!(
        candidates(inherited, "    void f() { Pro$0be.m(); }"),
        ["a.Probe", "b.Probe"]
    );
    // 非 public 的类、外层类非 public 的嵌套类不算
    let hidden = r#"
//- /a/Probe.java
package a;
public class Probe {}
//- /b/Probe.java
package b;
class Probe { public static void m() {} }
//- /c/Outer.java
package c;
class Outer { public static class Probe { public static void m() {} } }
"#;
    assert_eq!(
        candidates(hidden, "    void f() { Pro$0be.m(); }"),
        ["a.Probe", "b.Probe", "c.Outer.Probe"]
    );
    // 没有接口的枚举只多出 `values()`、`valueOf()`，确定没有别的同名成员
    let enums = r#"
//- /a/Probe.java
package a;
public enum Probe { ONE }
//- /b/Probe.java
package b;
public class Probe { public static void m() {} }
"#;
    assert_eq!(
        candidates(enums, "    void f() { Pro$0be.m(); }"),
        ["b.Probe", "a.Probe"]
    );
    assert_eq!(
        candidates(enums, "    void f() { Pro$0be.values(); }"),
        ["a.Probe", "b.Probe"]
    );
    // 枚举从 `Enum` 继承成员类型 `EnumDesc`
    let enum_desc = r#"
//- /a/Probe.java
package a;
public enum Probe { ONE }
//- /b/Probe.java
package b;
public class Probe { public static class EnumDesc {} }
"#;
    assert_eq!(
        candidates(
            enum_desc,
            "    Class<?> f() { return Pro$0be.EnumDesc.class; }"
        ),
        ["a.Probe", "b.Probe"]
    );
    // 接口的静态方法不继承
    let interface = r#"
//- /a/I.java
package a;
public interface I { static void m() {} }
//- /a/Probe.java
package a;
public class Probe implements I {}
//- /b/Probe.java
package b;
public class Probe { public static void m() {} }
"#;
    assert_eq!(
        candidates(interface, "    void f() { Pro$0be.m(); }"),
        ["a.Probe", "b.Probe"]
    );
    // 第 9 个候选声明了成员也不挤掉原来的第 8 个
    let mut many = String::new();
    for c in 'a'..='i' {
        let body = if c == 'i' {
            "public static void m() {}"
        } else {
            ""
        };
        many.push_str(&format!(
            "//- /{c}/Probe.java\npackage {c};\npublic class Probe {{ {body} }}\n"
        ));
    }
    let expected: Vec<String> = ('a'..='h').map(|c| format!("{c}.Probe")).collect();
    assert_eq!(candidates(&many, "    void f() { Pro$0be.m(); }"), expected);
    // `a.B.Probe` 和 `a$B.Probe` 导入名相同
    let dollar = r#"
//- /a/B/Probe.java
package a.B;
public class Probe { public static void m() {} }
//- /a$B/Probe.java
package a$B;
public class Probe {}
"#;
    assert_eq!(
        candidates(dollar, "    void f() { Pro$0be.m(); }"),
        ["a.B.Probe"]
    );
}

#[test]
fn assist_organize_imports() {
    let fx = fixture(
        "import java.util.Map;\nimport java.util.List;\nimport static java.lang.Math.max;\nimport java.util.List;\nimport java.util.Set;\n\nclass Ma$0in {\n    List<String> xs;\n    Map<String, String> m;\n    int f() { return max(1, 2); }\n}\n",
    );
    let text = assist(&fx, "organize_imports").expect("import 需要整理");
    assert!(
        text.starts_with(
            "import java.util.List;\nimport java.util.Map;\n\nimport static java.lang.Math.max;\n\nclass Main"
        ),
        "{text}"
    );
}

#[test]
fn generate_delegates_qualifies_a_shadowed_field() {
    let fx = fixture(
        "interface Backend {\n    int load(String backend);\n    int read(Backend backend);\n    void save(String key);\n}\nclass Main {\n    Backend back$0end;\n}\n",
    );
    let text = assist(&fx, "generate_delegates").unwrap();
    assert!(
        text.contains("return this.backend.load(backend);"),
        "{text}"
    );
    assert!(
        text.contains("return this.backend.read(backend);"),
        "{text}"
    );
    assert!(text.contains("backend.save(key);"), "{text}");
}

#[test]
fn assist_generate_constructor_and_accessors() {
    let fx = fixture("class Point {\n    private final int x;\n    private int y;\n    $0\n}\n");
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains(
            "    public Point(int x, int y) {\n        this.x = x;\n        this.y = y;\n    }\n}"
        ),
        "{text}"
    );

    let text = assist(&fx, "generate_getters_setters").unwrap();
    assert!(
        text.contains("    public int getX() {\n        return x;\n    }\n"),
        "{text}"
    );
    assert!(text.contains("public void setY(int y) {"), "{text}");
    assert!(!text.contains("setX"), "final 字段没有 setter: {text}");
}

/// JavaBeans 命名：第二位已是大写的名字（`pCustomerIdList`）不做首字母大写，
/// 生成的访问器是 `getpCustomerIdList` / `setpCustomerIdList`（IntelliJ 同此惯例）。
#[test]
fn assist_generate_accessors_keep_uppercase_second_char() {
    let fx = fixture(
        "class TestClass {\n    private java.util.List<Long> pCustomerIdList;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_getters_setters").unwrap();
    assert!(
        text.contains("    public java.util.List<Long> getpCustomerIdList() {\n        return pCustomerIdList;\n    }\n"),
        "{text}"
    );
    assert!(
        text.contains("public void setpCustomerIdList(java.util.List<Long> pCustomerIdList) {"),
        "{text}"
    );
    assert!(
        !text.contains("PCustomerIdList"),
        "第二位大写的名字不做首字母大写: {text}"
    );

    // 第二个字符不是大写字母（小写、数字、下划线）：照旧大写首字母
    let fx = fixture(
        "class C {\n    private int count;\n    private int x1;\n    private String a_b;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_getters_setters").unwrap();
    for method in ["getCount()", "setCount(int count)", "getX1()", "getA_b()"] {
        assert!(text.contains(method), "{method}: {text}");
    }
}

#[test]
fn assist_generate_constructor_calls_super_constructor() {
    // 父类没有无参构造器、只有一个可用的：形参加在前面、调用 `super(...)`
    let fx = fixture(
        "import java.util.List;\nclass Base<T> { Base(List<T> items) {} }\nclass Main extends Base<String> {\n    int value;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains(
            "    public Main(List<String> items, int value) {\n        super(items);\n        this.value = value;\n    }"
        ),
        "{text}"
    );
    // 父类有无参构造器：照旧靠隐式的 `super()`
    let fx = fixture(
        "class Base { Base() {} Base(int x) {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains("    public Main(int value) {\n        this.value = value;\n    }"),
        "{text}"
    );
    // 有多个可选的父类构造器、父类构造器声明了 throws、形参和字段同名：不提供
    for source in [
        "class Base { Base(int x) {} Base(String s) {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
        "class Base { Base(int x) throws Exception {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
        "class Base { Base(int value) {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "generate_constructor").is_none(), "{source}");
    }
}

#[test]
fn assist_equals_hash_code_qualifies_fields_named_like_generated_locals() {
    let source = "class Main {\n    int o;\n    String that;\n    long result;\n    $0\n}\n";
    let fx = fixture_with_level(source, 8);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(text.contains("return this.o == that.o"), "{text}");
    assert!(
        text.contains("java.util.Objects.equals(this.that, that.that)"),
        "{text}"
    );
    assert!(text.contains("result == that.result"), "{text}");
    let fx = fixture_with_level(source, 6);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(
        text.contains("result = 31 * result + (int) (this.result ^ (this.result >>> 32));"),
        "{text}"
    );
}

#[test]
fn assist_suppress_warning_merges_into_array_with_trailing_comma() {
    let fx = fixture(
        "class Main {\n    @SuppressWarnings({\"unchecked\",})\n    void existing() {\n        int ot$0her = 1;\n    }\n}\n",
    );
    let text = assist(&fx, "suppress_method").unwrap();
    assert!(
        text.contains("@SuppressWarnings({\"unchecked\", \"unused\"})"),
        "{text}"
    );
}

#[test]
fn assist_equals_hash_code_follows_language_level() {
    let source = "class Point {\n    int x;\n    String name;\n    int[] data;\n    $0\n}\n";

    // Java 6 没有 `java.util.Objects`：手写判空和经典的 31 * result 哈希
    let fx = fixture_with_level(source, 6);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(!text.contains("java.util.Objects"), "{text}");
    assert!(text.contains("x == that.x"), "{text}");
    assert!(
        text.contains("(name == null ? that.name == null : name.equals(that.name))"),
        "{text}"
    );
    assert!(
        text.contains("java.util.Arrays.equals(data, that.data)"),
        "{text}"
    );
    assert!(text.contains("        int result = x;\n"), "{text}");
    assert!(
        text.contains("        result = 31 * result + (name != null ? name.hashCode() : 0);\n"),
        "{text}"
    );
    assert!(
        text.contains("        result = 31 * result + java.util.Arrays.hashCode(data);\n"),
        "{text}"
    );
    assert!(text.contains("        return result;\n"), "{text}");

    // Java 7 起用 `Objects`
    let fx = fixture_with_level(source, 8);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(
        text.contains("java.util.Objects.equals(name, that.name)"),
        "{text}"
    );
    assert!(
        text.contains("return java.util.Objects.hash(x, name, java.util.Arrays.hashCode(data));"),
        "{text}"
    );
    assert!(!text.contains("31 * result"), "{text}");
}

#[test]
fn assist_implement_methods_in_an_abstract_class_is_generate_not_a_fix() {
    let source = "interface Listener<T> { void on(T value); boolean ready(); }\nabstract class Base imp$0lements Listener<String> {\n}\n";
    let fx = fixture(source);
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let found = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .find(|a| a.id == "implement_methods")
        .expect("an abstract class can implement its interfaces' methods");
    assert_eq!(found.kind, crate::assists::AssistKind::Generate);
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("    @Override\n    public void on(String value) {\n    }\n"),
        "{text}"
    );
    assert!(
        text.contains("    public boolean ready() {\n        return false;\n    }\n"),
        "{text}"
    );
}

/// Lombok 生成的构造器个数不对时不提供"创建构造器"：写了它，Lombok 就不生成原来的那个了。
#[test]
fn assist_create_constructor_is_not_offered_for_lombok_constructors() {
    for (class, offered) in [
        ("@lombok.Data class Task { final String name; }", false),
        ("@lombok.Builder class Task { String name; }", false),
        ("@lombok.Data class Task { Task(String name) {} }", true),
        ("class Task { Task(String name) {} }", true),
    ] {
        let fx = fixture(&format!(
            "{class}\nclass Use {{ Object o = new Ta$0sk(); }}\n"
        ));
        assert_eq!(
            assist(&fx, "create_constructor").is_some(),
            offered,
            "{class}"
        );
    }
}

/// 生成的方法用到的类型在当前文件里还看不见：一起加上 import（#685）。
#[test]
fn assist_implement_methods_imports_the_types_it_uses() {
    let fx = fixture(
        r#"
//- /a/model/BakedModel.java
package a.model;
public class BakedModel {}
//- /a/model/QuadContext.java
package a.model;
public class QuadContext {}
//- /a/model/Quad.java
package a.model;
public class Quad {}
//- /a/IBlockStateModel.java
package a;
import a.model.*;
import java.util.List;
public interface IBlockStateModel {
    BakedModel getModel(QuadContext context, List<Quad> quads);
}
//- /b/CustomBlockStateModel.java
package b;
import a.IBlockStateModel;
public class CustomBlockStateModel imp$0lements IBlockStateModel {
}
"#,
    );
    let text = assist(&fx, "implement_methods").unwrap();
    for import in [
        "import a.model.BakedModel;",
        "import a.model.Quad;",
        "import a.model.QuadContext;",
        "import java.util.List;",
    ] {
        assert_eq!(text.matches(import).count(), 1, "{import}: {text}");
    }
    assert!(
        text.starts_with(
            "package b;\nimport a.IBlockStateModel;\nimport a.model.BakedModel;\nimport a.model.Quad;\nimport a.model.QuadContext;\nimport java.util.List;\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "    public BakedModel getModel(QuadContext context, List<Quad> quads) {\n        return null;\n    }\n"
        ),
        "{text}"
    );
}

/// 已经能看见的类型（同包、`java.lang`、已有的 import）不再重复加。
#[test]
fn assist_implement_methods_skips_visible_types() {
    let fx = fixture(
        r#"
//- /a/Shape.java
package a;
import java.util.List;
public interface Shape { String name(); List<Point> points(); }
//- /a/Point.java
package a;
public class Point {}
//- /a/Circle.java
package a;
import java.util.List;
class Circle imp$0lements Shape {
}
"#,
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert_eq!(text.matches("import ").count(), 1, "{text}");
    assert!(text.contains("public List<Point> points()"), "{text}");
}

/// 抽象方法签名里的类型和实现类已导入的同名不同包类型冲突时，冲突类型用全限定名，
/// 其余无冲突类型照常加 import；生成后不再提示未实现抽象方法（openidea#15762）。
#[test]
fn assist_implement_methods_qualifies_conflicting_types_and_keeps_other_imports() {
    let base = r#"
//- /com/alibaba/fastjson/JSONObject.java
package com.alibaba.fastjson;
public class JSONObject {}
//- /com/alibaba/fastjson2/JSONObject.java
package com.alibaba.fastjson2;
public class JSONObject {}
//- /a/model/Extra.java
package a.model;
public class Extra {}
//- /a/Handler.java
package a;
import a.model.Extra;
import com.alibaba.fastjson2.JSONObject;
import java.util.List;
public interface Handler {
    JSONObject handle(JSONObject input, List<JSONObject> batch, Extra extra);
}
"#;
    let fx = fixture(&format!(
        r#"{base}//- /b/MyHandler.java
package b;
import a.Handler;
import com.alibaba.fastjson.JSONObject;
public class MyHandler imp$0lements Handler {{
    JSONObject existing;
}}
"#
    ));
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        !text.contains("import com.alibaba.fastjson2.JSONObject;"),
        "冲突类型不能加 import: {text}"
    );
    assert_eq!(text.matches("import a.model.Extra;").count(), 1, "{text}");
    assert_eq!(text.matches("import java.util.List;").count(), 1, "{text}");
    assert!(
        text.contains(
            "    public com.alibaba.fastjson2.JSONObject handle(com.alibaba.fastjson2.JSONObject input, List<com.alibaba.fastjson2.JSONObject> batch, Extra extra) {\n        return null;\n    }\n"
        ),
        "{text}"
    );

    // 套用生成结果后，抽象方法应已实现且不再报错
    let after_source = text.replacen("implements", "imp$0lements", 1);
    let after = fixture(&format!("{base}//- /b/MyHandler.java\n{after_source}"));
    assert_eq!(assist(&after, "implement_methods"), None, "{text}");
    let (file, _, _) = after.position();
    let errors: Vec<_> = ide_diagnostics::diagnostics(
        &after.db,
        file,
        &ide_diagnostics::DiagnosticsConfig::default(),
    )
    .into_iter()
    .filter(|d| d.severity == ide_diagnostics::Severity::Error)
    .collect();
    assert!(
        errors.is_empty(),
        "生成后不应再有编译错误: {errors:?}\n{text}"
    );
}

/// 签名里同时出现两个都尚未导入的同名不同包类：第一个导入后用简单名，第二个用全限定名。
#[test]
fn assist_implement_methods_qualifies_second_unimported_same_simple_name() {
    let fx = fixture(
        r#"
//- /com/alibaba/fastjson/JSONObject.java
package com.alibaba.fastjson;
public class JSONObject {}
//- /com/alibaba/fastjson2/JSONObject.java
package com.alibaba.fastjson2;
public class JSONObject {}
//- /a/Converter.java
package a;
public interface Converter {
    com.alibaba.fastjson.JSONObject convert(com.alibaba.fastjson2.JSONObject input);
}
//- /b/MyConverter.java
package b;
import a.Converter;
public class MyConverter imp$0lements Converter {
}
"#,
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert_eq!(
        text.matches("import com.alibaba.fastjson.JSONObject;")
            .count(),
        1,
        "{text}"
    );
    assert!(
        !text.contains("import com.alibaba.fastjson2.JSONObject;"),
        "{text}"
    );
    assert!(
        text.contains(
            "    public JSONObject convert(com.alibaba.fastjson2.JSONObject input) {\n        return null;\n    }\n"
        ),
        "{text}"
    );
}

/// 成员类外层名冲突、类体自身内部类同名、以及方法类型参数界和遮蔽冲突都应写成全限定名。
#[test]
fn assist_implement_methods_qualifies_member_class_inner_class_and_type_param_conflicts() {
    let fx = fixture(
        r#"
//- /com/a/Box.java
package com.a;
public class Box {}
//- /com/b/Box.java
package com.b;
public class Box {
    public static class Item {}
}
//- /com/b/Payload.java
package com.b;
public class Payload {}
//- /com/b/Tag.java
package com.b;
public class Tag {}
//- /a/Service.java
package a;
import com.b.Box;
import com.b.Payload;
import com.b.Tag;
public interface Service {
    Box.Item item();
    <T extends Payload> void accept(T value);
    <Tag> Tag tag(com.b.Tag raw);
}
//- /b/ServiceImpl.java
package b;
import a.Service;
import com.a.Box;
public class ServiceImpl imp$0lements Service {
    static class Payload {}
    Box existing;
}
"#,
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("    public com.b.Box.Item item() {\n        return null;\n    }\n"),
        "{text}"
    );
    assert!(
        text.contains("    public <T extends com.b.Payload> void accept(T value) {\n    }\n"),
        "{text}"
    );
    assert!(
        text.contains("    public <Tag> Tag tag(com.b.Tag raw) {\n        return null;\n    }\n"),
        "{text}"
    );
    assert!(!text.contains("import com.b.Box;"), "{text}");
    assert!(!text.contains("import com.b.Payload;"), "{text}");
    assert!(!text.contains("import com.b.Tag;"), "{text}");
}

/// 父类构造器的形参类型与子类已有 import 同名冲突时，生成构造器用全限定名。
#[test]
fn assist_generate_constructor_qualifies_conflicting_super_param_type() {
    let fx = fixture(
        r#"
//- /com/alibaba/fastjson/JSONObject.java
package com.alibaba.fastjson;
public class JSONObject {}
//- /com/alibaba/fastjson2/JSONObject.java
package com.alibaba.fastjson2;
public class JSONObject {}
//- /a/Base.java
package a;
import com.alibaba.fastjson2.JSONObject;
public class Base {
    public Base(JSONObject data) {}
}
//- /b/Sub.java
package b;
import a.Base;
import com.alibaba.fastjson.JSONObject;
public class Sub$0 extends Base {
    JSONObject local;
}
"#,
    );
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains("public Sub(com.alibaba.fastjson2.JSONObject data, JSONObject local)"),
        "{text}"
    );
    assert!(
        !text.contains("import com.alibaba.fastjson2.JSONObject;"),
        "{text}"
    );
}

/// 泛型方法在父类里已经实现：两边的类型参数不是同一个，签名仍然相同；上界不同的才是另一个方法。
#[test]
fn assist_implement_methods_knows_inherited_generic_implementations() {
    let service = "import java.util.function.Function;\ninterface Repo<T> { <V> V getObj(T key, Function<? super Object, V> mapper); }\nabstract class Base<T> implements Repo<T> {\n    public <V> V getObj(T key, Function<? super Object, V> mapper) { return null; }\n}\ninterface Service extends Repo<String> {}\n";
    let fx = fixture(&format!(
        "{service}class Impl$0 extends Base<String> implements Service {{}}\n"
    ));
    assert_eq!(assist(&fx, "implement_methods"), None);
    assert_eq!(assist(&fx, "make_class_abstract"), None);

    let fx = fixture(
        "interface A { <V extends Number> void put(V value); }\nabstract class Base { public <V extends String> void put(V value) {} }\nclass Impl$0 extends Base implements A {}\n",
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("<V extends Number> void put(V value)"),
        "{text}"
    );
}

#[test]
fn assist_implement_methods_and_add_override() {
    let fx = fixture(
        "interface Shape { double area(); String name(); }\nclass Circle imp$0lements Shape {\n    public String name() { return \"c\"; }\n}\n",
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("    @Override\n    public double area() {\n        return 0;\n    }\n"),
        "{text}"
    );
    assert_eq!(
        text.matches("name()").count(),
        2,
        "已实现的方法不重复生成: {text}"
    );

    let fx = fixture(
        "interface Shape { String name(); }\nclass Circle implements Shape {\n    public String na$0me() { return \"c\"; }\n}\n",
    );
    let text = assist(&fx, "add_override").unwrap();
    assert!(
        text.contains("    @Override\n    public String name()"),
        "{text}"
    );
}

#[test]
fn field_from_parameter_requires_definite_initialization_and_visible_type() {
    for source in [
        "class C { <T> C(T va$0lue){} }",
        "class P { int value=7; } class C extends P { C(int va$0lue){} int read(){return value;} }",
        "class C { C(int va$0lue){ throw new IllegalStateException(); } }",
        "class C { C(int va$0lue){ if(value<0) throw new IllegalStateException(); else throw new IllegalArgumentException(); } }",
        "class C { C(int va$0lue){ while(true){} } }",
        "class C { C(int va$0lue){ {throw new IllegalStateException();} } }",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "field_from_parameter").is_none(), "{source}");
    }
    // IntelliJ-style fallback: when definite assignment cannot be proven,
    // create a mutable field rather than dropping an otherwise valid action.
    for source in [
        "class C { C(int va$0lue){} C(){} }",
        "class C { C(int va$0lue){ if(value < 0) return; } }",
        "class C { C(int va$0lue){ return; } }",
        "class C { C(int va$0lue){ this(); return; } C(){} }",
        "class C { C(int va$0lue){ try { return; } finally {} } }",
        "class C { C(int va$0lue){ do { return; } while(false); } }",
        "class C { C(int va$0lue){ while(1<2){ if(value<0) return; } } }",
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "field_from_parameter").unwrap_or_else(|| panic!("{source}"));
        assert!(text.contains("private int value;"), "{text}");
        assert!(text.contains("this.value = value;"), "{text}");
        assert!(!text.contains("private final int value;"), "{text}");
        if source.contains("this();") {
            assert!(
                text.find("this();") < text.find("this.value = value;"),
                "{text}"
            );
        }
        if source.contains("return;") {
            assert!(
                text.find("this.value = value;") < text.find("return;"),
                "{text}"
            );
        }
    }
    let fx = fixture(
        "class C { C(int va$0lue){ try { throw new IllegalStateException(); } finally {} } }",
    );
    assert!(assist(&fx, "field_from_parameter").is_none());
    // Unknown reachability must not append an unreachable assignment or
    // remove a safe constructor action.
    let fx = fixture("class C { C(int va$0lue){ while(1<2){} } }");
    let text = assist(&fx, "field_from_parameter").unwrap();
    assert!(text.contains("private final int value;"), "{text}");
    assert!(
        text.find("this.value = value;") < text.find("while("),
        "{text}"
    );
    let fx = fixture("class C { C(int va$0lue[]){} }");
    let text = assist(&fx, "field_from_parameter").unwrap();
    assert!(text.contains("private final int value[];"), "{text}");
    assert!(text.contains("this.value = value;"), "{text}");
    for source in [
        "class C<T> { C(T va$0lue){} }",
        "class C { <T> C(int va$0lue){} }",
        "class C { C(int va$0lue){ Runnable r=()->{return;}; } }",
        "class C { C(int va$0lue){ if(value<0) throw new IllegalStateException(); } }",
        "class C { C(int va$0lue){ while(true){ if(value<0) break; value--; } } }",
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "field_from_parameter").unwrap_or_else(|| panic!("{source}"));
        assert!(text.contains("private final "), "{text}");
    }
}

#[test]
fn assist_extract_variable() {
    let source = "class Main {\n    int f(int a, int b) {\n        return a * b + 1;\n    }\n}\n";
    let fx = fixture(source);
    let start = source.find("a * b").unwrap() as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + 5).into()),
    };
    let found = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .find(|a| a.id == "extract_variable")
        .expect("选中的表达式可以提取");
    let text = &apply_change(&fx, &found.change)[0].1;
    assert!(
        text.contains("        int extracted = a * b;\n        return extracted + 1;\n"),
        "{text}"
    );
}

#[test]
fn split_join_declaration_keep_dimensions_and_constant_status() {
    let fx = fixture("class C { int f(){int a$0[]=new int[]{1};return a[0];} }");
    let text = assist(&fx, "split_declaration").unwrap();
    assert!(
        text.contains("int a[];") && text.contains("a = new int[]{1};"),
        "{text}"
    );
    let fx = fixture("class C { int f(){int a$0[];a=new int[]{2};return a[0];} }");
    let text = assist(&fx, "join_declaration").unwrap();
    assert!(text.contains("int a[] = new int[]{2};"), "{text}");
    for (id, source) in [
        ("split_declaration", r#"class C { boolean f(){final String s$0="a";return (s+"b")=="ab";} }"#),
        ("join_declaration", r#"class C { boolean f(){final String s$0;s="a";return (s+"b")=="ab";} }"#),
        ("split_declaration", "class C { int f(int n){final int x$0=1;switch(n){case x:return 1;default:return 0;}} }"),
        ("split_declaration", "class C { static final int K=1;int f(){final int x$0=K+1;return x;} }"),
        ("join_declaration", "class C { static final int K=1;int f(){final int x$0;x=K+1;return x;} }"),
        ("join_declaration", "class C { int f(){int x$0; /* retain this */ x=1;return x;} }"),
    ] {
        assert!(assist(&fixture(source), id).is_none(), "{id}: {source}");
    }
    for (id, source) in [
        (
            "split_declaration",
            "class C { int compute(){return 1;}int f(){final int x$0=compute();return x;} }",
        ),
        (
            "join_declaration",
            "class C { int compute(){return 1;}int f(){final int x$0;x=compute();return x;} }",
        ),
    ] {
        assert!(assist(&fixture(source), id).is_some(), "{id}: {source}");
    }
}

#[test]
fn split_join_declaration_distinguish_constant_and_runtime_reads() {
    let runtime_cases = [
        ("int", "count", ""),
        ("String", "user.name", ""),
        ("int", "mutable + 1", "int mutable=2;"),
        ("int", "runtime + 1", "final int runtime=count;"),
        ("int", "user.constant", ""),
        ("int", "this.constant", ""),
        ("int", "READ", ""),
        ("int", "1/0", ""),
        ("int", "ZERO", ""),
    ];
    for (ty, rhs, prelude) in runtime_cases {
        for (id, separator) in [("split_declaration", "="), ("join_declaration", ";x=")] {
            let source = format!(
                "class C {{ String name; final int constant=1; static final C USER=new C(); static final int READ=USER.constant; static final int ZERO=1/0; {ty} f(C user,int count){{{prelude}final {ty} x$0{separator}{rhs};return x;}} }}"
            );
            let text = assist(&fixture(&source), id).unwrap_or_else(|| panic!("{id}: {source}"));
            if id == "split_declaration" {
                assert!(text.contains(&format!("final {ty} x;")), "{text}");
                assert!(text.contains(&format!("x = {rhs};")), "{text}");
            } else {
                assert!(text.contains(&format!("final {ty} x = {rhs};")), "{text}");
            }
        }
    }
    let constant_cases = [
        ("int", "K+1", ""),
        ("int", "C.K+1", ""),
        ("int", "local+1", "final int local=2;"),
        (
            "int",
            "local2+1",
            "final int local=2;final int local2=local+1;",
        ),
        ("String", "local+\"b\"", "final String local=\"a\";"),
        ("String", "\"\"\"\nhello\n\"\"\"", ""),
        (
            "String",
            "local+\"!\"",
            "final String local=\"\"\"\nhello\n\"\"\";",
        ),
        ("double", "0x1.0p0", ""),
        ("double", "local+1", "final double local=0x1.0p0;"),
        ("String", r#""\uD800""#, ""),
    ];
    for (ty, rhs, prelude) in constant_cases {
        for (id, separator) in [("split_declaration", "="), ("join_declaration", ";x=")] {
            let source = format!(
                "class C {{ static final int K=1; {ty} f(){{{prelude}final {ty} x$0{separator}{rhs};return x;}} }}"
            );
            assert!(assist(&fixture(&source), id).is_none(), "{id}: {source}");
        }
    }
    let declarations = (1..=24)
        .map(|i| format!("final int v{i}=v{}+1;", i - 1))
        .collect::<String>();
    for (id, separator) in [("split_declaration", "="), ("join_declaration", ";x=")] {
        let source = format!(
            "class C {{ int f(){{final int v0=1;{declarations}final int x$0{separator}v24;return x;}} }}"
        );
        assert!(assist(&fixture(&source), id).is_none(), "{id}: {source}");
    }
}

#[test]
fn split_join_declaration_constant_evaluator_matches_local_and_field_values() {
    use syntax::ast::{self, AstNode};
    let fx = fixture(
        r#"class C {
            static final int K=2;
            static final C USER=new C();
            final int constant=1;
            static final int READ=USER.constant;
            void f(C user, int count) {
                final byte a=1;
                final int b=a+K;
                final int local=b+1;
                final int qualified=C.K+1;
                final int parameter=count;
                final int instance=user.constant;
                final int indirect=READ;
                final int runtime=parameter+1;
                final String prefix="a";
                final String string=prefix+"b";
            }
        }"#,
    );
    let file = fx.file().source;
    let sema = hir::Semantics::new(&fx.db);
    let root = sema.parse(file);
    for (name, expected) in [
        ("local", Some(hir::Constant::Int(4))),
        ("qualified", Some(hir::Constant::Int(3))),
        ("parameter", None),
        ("instance", None),
        ("indirect", None),
        ("runtime", None),
        ("string", Some(hir::Constant::Str("ab".into()))),
    ] {
        let expr = root
            .syntax()
            .descendants()
            .filter_map(ast::VariableDeclarator::cast)
            .find(|decl| decl.name().is_some_and(|n| n.text() == name))
            .unwrap()
            .initializer()
            .unwrap();
        let body = sema.body_of(file, expr.syntax()).unwrap();
        assert_eq!(
            hir::strict_expr_constant(&fx.db, &sema.infer(body), expr.syntax()).ok(),
            expected,
            "{name}"
        );
    }
}

#[test]
fn split_join_declaration_repeated_constants_have_bounded_work() {
    // The shared evaluator bounds deeply nested references. Unknown
    // must not permit a potentially unsafe constant-variable rewrite.
    let declarations = (1..=30)
        .map(|i| format!("final double d{i}=d{}+d{};", i - 1, i - 1))
        .collect::<String>();
    for (id, separator) in [("split_declaration", "="), ("join_declaration", ";x=")] {
        let prefix = format!("class C {{ double f(int count){{final double d0=0x1.0p0;{declarations}final double x$0{separator}");
        let constant = format!("{prefix}d30;return x;}} }}");
        assert!(assist(&fixture(&constant), id).is_none(), "{id}");
        let runtime = format!("{prefix}d30+count;return x;}} }}");
        assert!(assist(&fixture(&runtime), id).is_some(), "{id}");
    }
}

#[test]
fn assist_flip_binary_requires_operands_that_can_swap() {
    let wrap = |body: &str| {
        format!(
            "class Main {{\n    int n;\n    Integer boxed;\n    static boolean first() {{ return false; }}\n    static boolean second() {{ return true; }}\n    boolean f(int a, int b, String s) {{\n        return {body};\n    }}\n}}\n"
        )
    };
    // 有副作用、可能抛异常（空指针、拆箱、除零）的操作数不能交换
    for body in [
        "first() $0&& second()",
        "s != null $0&& s.isEmpty()",
        "a > 0 $0&& boxed > 0",
        "b != 0 $0&& a / b > 1",
        "first() $0== second()",
    ] {
        let fx = fixture(&wrap(body));
        assert!(assist(&fx, "flip_binary").is_none(), "{body}");
    }
    // 基本类型的名字和字段、常量：可以
    for (body, flipped) in [
        ("a > 0 $0&& this.n < b", "this.n < b && a > 0"),
        ("a $0< b", "b > a"),
        ("first() $0== true", "true == first()"),
    ] {
        let fx = fixture(&wrap(body));
        let text = assist(&fx, "flip_binary").unwrap_or_else(|| panic!("{body}"));
        assert!(text.contains(&format!("return {flipped};")), "{text}");
    }
}

#[test]
fn remove_redundant_else_preserves_mixed_layout_and_local_type_scope() {
    let fx = fixture("class C { int f(boolean b){int value=0;if(b)return -1;e$0lse {value+=1;\n    value+=2;\n}return value;} }");
    let text = assist(&fx, "remove_redundant_else").unwrap();
    assert!(
        text.contains("return -1;\n{value+=1;\n    value+=2;\n}"),
        "{text}"
    );
    assert!(!text.contains("else"), "{text}");
    let fx = fixture("class C { static class Kind {} int f(boolean b){if(b)return -1; e$0lse {\n    class Kind {}\n}\nreturn new Kind().hashCode();} }");
    let text = assist(&fx, "remove_redundant_else").unwrap();
    assert!(
        text.contains("return -1;\n{\n    class Kind {}\n}\nreturn new Kind()"),
        "{text}"
    );
    assert!(!text.contains("else"), "{text}");
}

#[test]
fn assist_flip_equals_allows_deliberate_null_and_order_changes() {
    for (body, flipped) in [
        (r#"return "x".eq$0uals(s);"#, r#"s.equals("x")"#),
        (r#"return s.eq$0uals("x");"#, r#""x".equals(s)"#),
        (
            "return first().eq$0uals(second());",
            "second().equals(first())",
        ),
        (
            r#"String a = "x"; a = s; return a.eq$0uals("x");"#,
            r#""x".equals(a)"#,
        ),
        (
            "return a.getId().eq$0uals(b.getId());",
            "b.getId().equals(a.getId())",
        ),
        ("return a.eq$0uals(b);", "b.equals(a)"),
        ("return s.eq$0uals(array);", "array.equals(s)"),
        ("return this.eq$0uals(s);", "s.equals(this)"),
        (
            "return s.eq$0uals((Object) null);",
            "((Object) null).equals(s)",
        ),
        (r#"return "a".eq$0uals("b");"#, r#""b".equals("a")"#),
        (
            r#"String x = "a"; final String y = new String("b"); return x.eq$0uals(y);"#,
            "y.equals(x)",
        ),
        (
            "Integer x = 1; Integer y = 2; return x.eq$0uals(y);",
            "y.equals(x)",
        ),
    ] {
        let fx = fixture(&format!(
            r#"
class Other {{ String getId() {{ return "x"; }} }}
class Main {{
    String first() {{ return "x"; }}
    String second() {{ return "x"; }}
    boolean f(String s, Main a, Other b, int[] array) {{
        {body}
    }}
    String getId() {{ return "x"; }}
}}
"#
        ));
        let text = assist(&fx, "flip_equals").unwrap_or_else(|| panic!("{body}"));
        assert!(text.contains(&format!("return {flipped};")), "{text}");
    }

    let fx =
        fixture("class Main { <T> boolean f(T t, Object value) { return value.eq$0uals(t); } }");
    assert!(assist(&fx, "flip_equals")
        .unwrap()
        .contains("t.equals(value)"));
}

#[test]
fn assist_flip_equals_requires_object_equals_on_both_sides() {
    for source in [
        // Original overload is not the conventional Object signature.
        "class A { boolean equals(B b) { return true; } } class B {} class Main { boolean f(A a, B b) { return a.eq$0uals(b); } }",
        // Original call is Object.equals, but the flipped overload wins.
        "class A {} class B { boolean equals(A a) { return false; } } class Main { boolean f(A a, B b) { return a.eq$0uals(b); } }",
        // Inherited overload also wins on the flipped receiver.
        "class A {} class Base { public boolean equals(A a) { return false; } } class B extends Base {} class Main { boolean f(A a, B b) { return a.eq$0uals(b); } }",
        // A generic overload can become applicable after the swap.
        "class A {} class B { <T extends A> boolean equals(T t) { return false; } } class Main { boolean f(A a, B b) { return a.eq$0uals(b); } }",
        // A target-typed conditional may acquire a narrower standalone type and select an overload.
        "class A {} class B { boolean equals(A a) { return false; } } class C extends B {} class Main { boolean f(A a, B b, C c, boolean flag) { return a.eq$0uals(flag ? b : c); } }",
        // The inferred type of an anonymous instance may omit its own overloads.
        "class A {} class Main { boolean f(A a) { return a.eq$0uals(new Object() { boolean equals(A a) { return false; } }); } }",
        // A bare super, null, and primitive value cannot become an argument/receiver.
        "class A {} class B extends A { boolean f(A a) { return super.eq$0uals(a); } }",
        "class Main { boolean f(String s) { return s.eq$0uals(null); } }",
        "class Main { boolean f(String s) { return s.eq$0uals(1); } }",
        // An unresolved or incomplete reference is not proof of a valid call.
        "class Main { boolean f(String s) { return s.eq$0uals(unknown); } }",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "flip_equals").is_none(), "{source}");
    }
}

#[test]
fn assist_remove_redundant_else_rejects_name_clashes() {
    for body in [
        // else 里的变量和外层的局部变量同名
        "int y = 3;\n        if (x < 0) {\n            return 0;\n        } e$0lse {\n            int y = x;\n            return y;\n        }",
        // 后面引用的同名字段会改指向 else 里的变量
        "if (x < 0) {\n            return 0;\n        } e$0lse {\n            int z = x;\n            System.out.println(z);\n        }\n        return z;",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    int z;\n    int f(int x) {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "remove_redundant_else").is_none(), "{body}");
    }
    let fx = fixture(
        "class Main {\n    int f(int x) {\n        if (x < 0) {\n            return 0;\n        } e$0lse {\n            int y = x;\n            return y;\n        }\n    }\n}\n",
    );
    let text = assist(&fx, "remove_redundant_else").unwrap();
    assert!(
        text.contains("            return 0;\n        }\n        int y = x;\n        return y;\n"),
        "{text}"
    );
}

#[test]
fn conditional_rewrites_preserve_lhs_evaluation_and_numeric_conversion() {
    let unsafe_cases = [
        ("ternary_to_if", "class C { int f(){ int i=0; int[] a=new int[2]; a[i++]=i==1 $0? 10 : 20; return a[0]; } }"),
        ("ternary_to_if", "class C { int f(){ int x=1; x+=x++==1 $0? 12 : 22; return x; } }"),
        ("ternary_to_if", "class C { Object f(boolean b){ return b $0? 1 : 2.0; } }"),
        ("if_to_ternary", "class C { int f(){ int i=0; int[] a=new int[2]; $0if(i==0)a[i++]=11;else a[i++]=21; return a[0]; } }"),
        ("if_to_ternary", "class C { int f(){ int x=1; $0if(x++==1)x+=13;else x+=23; return x; } }"),
        ("if_to_ternary", "class C { Object f(boolean b){ $0if(b)return 3;else return 4.0; } }"),
        ("if_to_ternary", "class C { String x; void f(Object o){ $0if(o instanceof String x)x=\"a\";else x=\"b\"; } }"),
    ];
    for (id, source) in unsafe_cases {
        assert!(assist(&fixture(source), id).is_none(), "{id}: {source}");
    }
    for (id, source) in [
        (
            "ternary_to_if",
            "class C { int f(boolean b){ int x=0; x=b $0? 15 : 25; return x; } }",
        ),
        (
            "if_to_ternary",
            "class C { int f(boolean b){ int x=0; $0if(b)x=16;else x=26; return x; } }",
        ),
        (
            "ternary_to_if",
            r#"class C { String f(boolean b){ return b $0? "x" : null; } }"#,
        ),
        (
            "if_to_ternary",
            r#"class C { String f(boolean b){ $0if(b)return "x";else return null; } }"#,
        ),
        (
            "ternary_to_if",
            "class C { int f(boolean b){ int x=1; x+=b $0? 2 : 3; return x; } }",
        ),
        (
            "if_to_ternary",
            "class C { int f(boolean b){ int x=1; $0if(b)x+=2;else x+=3; return x; } }",
        ),
    ] {
        assert!(assist(&fixture(source), id).is_some(), "{id}: {source}");
    }
    let fx = fixture(
        "class C { int f(boolean b){ int a[] = b $0? new int[]{1} : new int[]{2}; return a[0]; } }",
    );
    assert!(assist(&fx, "ternary_to_if").unwrap().contains("int a[];"));
}

#[test]
fn conditional_rewrites_allow_stable_field_receivers() {
    let prefix = "class C { C user; C child; int value; boolean check(){user=child;return true;} C next(){return user;}";
    for (id, body, expected) in [
        (
            "if_to_ternary",
            "void f(boolean b){ $0if(b)user.value=1;else user.value=2; }",
            "user.value = b ? 1 : 2;",
        ),
        (
            "ternary_to_if",
            "void f(boolean b){ user.value=b $0? 1 : 2; }",
            "user.value = 1;",
        ),
        (
            "if_to_ternary",
            "void f(C p){ $0if(check())p.value=1;else p.value=2; }",
            "p.value = check() ? 1 : 2;",
        ),
        (
            "ternary_to_if",
            "void f(){ C p=user; p.value=check() $0? 1 : 2; }",
            "p.value = 1;",
        ),
        (
            "if_to_ternary",
            "void f(C p, int x){ $0if(++x>0)p.value=1;else p.value=2; }",
            "p.value = ++x>0 ? 1 : 2;",
        ),
        (
            "if_to_ternary",
            "void f(boolean b){ $0if(!b)this.user.child.value=1;else this.user.child.value=2; }",
            "this.user.child.value = !b ? 1 : 2;",
        ),
        (
            "if_to_ternary",
            "void f(C p){ $0if(p!=null)user.child.value=1;else user.child.value=2; }",
            "user.child.value = p!=null ? 1 : 2;",
        ),
    ] {
        let source = format!("{prefix}{body}}}");
        let text = assist(&fixture(&source), id).unwrap_or_else(|| panic!("{id}: {source}"));
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn conditional_rewrites_reject_receiver_mutation_or_binding_changes() {
    let prefix = "class C { C user; C child; int value; boolean check(){user=child;return true;} C next(){return user;}";
    for (id, body) in [
        (
            "if_to_ternary",
            "void f(C p){ $0if((p=child)!=null)p.value=1;else p.value=2; }",
        ),
        (
            "ternary_to_if",
            "void f(C p){ p.value=(p=child)!=null $0? 1 : 2; }",
        ),
        (
            "if_to_ternary",
            "void f(){ $0if(check())user.value=1;else user.value=2; }",
        ),
        (
            "if_to_ternary",
            "void f(C p){ $0if(check())p.child.value=1;else p.child.value=2; }",
        ),
        (
            "ternary_to_if",
            "void f(boolean b){ next().value=b $0? 1 : 2; }",
        ),
        (
            "if_to_ternary",
            "void f(boolean b){ $0if(b)next().value=1;else next().value=2; }",
        ),
        (
            "if_to_ternary",
            "void f(Object o){ $0if(o instanceof C user)user.value=1;else user.value=2; }",
        ),
        (
            "ternary_to_if",
            "void f(Object o){ user.value=o instanceof C user $0? 1 : 2; }",
        ),
        (
            "if_to_ternary",
            "void f(int n){ $0if(1/n>0)user.child.value=1;else user.child.value=2; }",
        ),
        (
            "if_to_ternary",
            r#"void f(Object x){ $0if("" + x == "x")user.value=1;else user.value=2; }"#,
        ),
        (
            "if_to_ternary",
            "static class Other{static boolean flag;} void f(){ $0if(Other.flag)user.value=1;else user.value=2; }",
        ),
    ] {
        let source = format!("{prefix}{body}}}");
        assert!(assist(&fixture(&source), id).is_none(), "{id}: {source}");
    }
}

#[test]
fn conditional_rewrites_preserve_volatile_publication_order() {
    let prefix = "class C { C user; int value; volatile boolean ready;";
    for (id, body) in [
        (
            "if_to_ternary",
            "void f(){ $0if(ready)user.value=1;else user.value=2; }",
        ),
        ("ternary_to_if", "void f(){ user.value=ready $0? 1 : 2; }"),
    ] {
        let source = format!("{prefix}{body}}}");
        assert!(assist(&fixture(&source), id).is_none(), "{id}: {source}");
    }
    let source = format!("{prefix}void f(C p){{ $0if(ready)p.value=1;else p.value=2; }}}}");
    let text = assist(&fixture(&source), "if_to_ternary").unwrap();
    assert!(text.contains("p.value = ready ? 1 : 2;"), "{text}");
}

#[test]
fn assist_convert_to_enhanced_for_rejects_modified_collections() {
    for body in [
        // 体里给数组重新赋值
        "int[] a = {1, 2};\n        int total = 0;\n        f$0or (int i = 0; i < a.length; i++) {\n            if (total == 0) a = new int[]{9, 9};\n            total += a[i];\n        }",
        // 改别的元素
        "int[] a = {1, 2};\n        int total = 0;\n        f$0or (int i = 0; i < a.length; i++) {\n            total += a[i];\n            a[1] = 5;\n        }",
        // 自增当前元素
        "int[] a = {1, 2};\n        int total = 0;\n        f$0or (int i = 0; i < a.length; i++) {\n            a[i]++;\n        }",
        // 往列表里加元素
        "java.util.List<String> list = new java.util.ArrayList<>();\n        int total = 0;\n        f$0or (int i = 0; i < list.size(); i++) {\n            total += list.get(i).length();\n            if (total < 3) list.add(\"x\");\n        }",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    void f() {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "convert_to_enhanced_for").is_none(), "{body}");
    }
    let fx = fixture(
        "class Main {\n    int f(int[] values) {\n        int total = 0;\n        f$0or (int i = 0; i < values.length; i++) {\n            total += values[i];\n        }\n        return total;\n    }\n}\n",
    );
    let text = assist(&fx, "convert_to_enhanced_for").unwrap();
    assert!(text.contains("for (int value : values) {"), "{text}");
}

#[test]
fn switch_arrow_keeps_inline_statement_spans_and_combined_null_default() {
    let fx = fixture("class C { int f(int n){int x=0;sw$0itch(n){case 0: x=1; x+=2;break;default:x=4;}return x;} }");
    let text = assist(&fx, "switch_to_arrow").unwrap();
    assert!(text.contains("case 0 -> {\n    x=1; x+=2;"), "{text}");
    assert_eq!(text.matches("switch(n)").count(), 1, "{text}");
    let fx = fixture("class C { int f(int n){sw$0itch(n){case 0:return 1;default:return 2;}} }");
    let text = assist(&fx, "switch_to_arrow").unwrap();
    assert_eq!(text.matches("switch(n)").count(), 1, "{text}");
    assert!(text.contains("case 0 -> {\n    return 1;"), "{text}");
    assert!(text.contains("default -> {\n    return 2;"), "{text}");
    let fx = fixture("class C { String f(String s){String r;sw$0itch(s){case \"x\":r=\"x\";break;case null, default:r=\"other\";}return r;} }");
    let text = assist(&fx, "switch_to_arrow").unwrap();
    assert!(text.contains("case null, default ->"), "{text}");
}

/// 只选中空白（一行的缩进、两条语句之间）时没有可以提取的东西，也不能崩溃。
#[test]
fn assists_on_a_whitespace_selection() {
    let source = "class C {\r\n\tvoid f(int a) {\r\n\t\tint b = a + 1;\r\n\t\t\r\n\t}\r\n}\r\n";
    for needle in ["\t\t", "\r\n\t\t\r\n\t", " ", "\r\n"] {
        for id in ["extract_variable", "extract_field", "extract_method"] {
            assert!(
                assist_on_selection(source, needle, id).is_none(),
                "{id} {needle:?}"
            );
        }
    }
    // 表达式两端多选的空白不影响提取
    assert!(assist_on_selection(source, " a + 1", "extract_variable").is_some());
}

#[test]
fn assist_extract_variable_keeps_evaluation_order() {
    let tail = "    static int count;\n    static int first() { count = 1; return 0; }\n    static int second() { return count; }\n    static void use(int a, int b) {}\n    static void use(String a, int b) {}\n}\n";
    // 前面的调用可能改写它读的状态 / 它改写了前面读的局部变量
    for (body, needle) in [
        ("use(first(), second());", "second()"),
        ("use(first(), count);", "count"),
        ("int i = 0;\n        use(i, i++);", "i++"),
    ] {
        let source = format!(
            "class Main {{\n    void f(int k, String s) {{\n        {body}\n    }}\n{tail}"
        );
        assert!(
            assist_on_selection(&source, needle, "extract_variable").is_none(),
            "{body}"
        );
    }
    // 只读没被改写的局部变量；前面只有不改变状态的 `String` 方法：仍然可以
    let source = format!("class Main {{\n    void f(int k, String s) {{\n        use(first(), k + 1);\n        use(s.trim(), second());\n    }}\n{tail}");
    let text = assist_on_selection(&source, "k + 1", "extract_variable").unwrap();
    assert!(
        text.contains("int extracted = k + 1;\n        use(first(), extracted);"),
        "{text}"
    );
    let text = assist_on_selection(&source, "second()", "extract_variable").unwrap();
    assert!(
        text.contains(" = second();\n        use(s.trim(), "),
        "{text}"
    );
}

#[test]
fn assist_extract_adds_imports_for_shortened_types() {
    let source = "class Main {\n    int f() {\n        return new java.util.ArrayList<String>().size();\n    }\n}\n";
    let text = assist_on_selection(
        source,
        "new java.util.ArrayList<String>()",
        "extract_variable",
    )
    .unwrap();
    assert!(text.contains("import java.util.ArrayList;"), "{text}");
    assert!(
        text.contains("ArrayList<String> arrayList = new java.util.ArrayList<String>();"),
        "{text}"
    );
    let text = assist_on_selection(
        source,
        "new java.util.ArrayList<String>()",
        "extract_method",
    )
    .unwrap();
    assert!(text.contains("import java.util.ArrayList;"), "{text}");
    assert!(
        text.contains("private ArrayList<String> extracted()"),
        "{text}"
    );

    // 简单名被文件里自己的类占用了：只能写全限定名，不提供
    let source = "class Main {\n    int f() {\n        return new java.util.ArrayList<String>().size();\n    }\n}\nclass ArrayList {}\n";
    assert!(assist_on_selection(
        source,
        "new java.util.ArrayList<String>()",
        "extract_variable"
    )
    .is_none());
}

#[test]
fn assist_extract_variable_fills_unbound_diamond_arguments() {
    // A diamond without a target type leaves the constructed class's own type parameters; they
    // are not in scope at the declaration, so they become `Object`. Type variables that are in
    // scope stay.
    let source = "import java.util.HashMap;\nimport java.util.List;\nclass Main {\n    <T> void f(List<T> items) {\n        new HashMap<>();\n        items.get(0);\n    }\n}\n";
    let text = assist_on_selection(source, "new HashMap<>()", "extract_variable").unwrap();
    assert!(
        text.contains("HashMap<Object, Object> hashMap = new HashMap<>();"),
        "{text}"
    );
    let text = assist_on_selection(source, "items.get(0)", "extract_variable").unwrap();
    assert!(
        text.contains("T t = items.get(0);") || text.contains("T get = items.get(0);"),
        "{text}"
    );
}

#[test]
fn assist_extract_variable_from_a_whole_statement() {
    // `holder.getNames();` on its own (also what the `.var` postfix template selects): the
    // statement becomes the declaration.
    let source = "import java.util.List;\nclass Main {\n    List<String> getNames() { return null; }\n    void f(Object o) {\n        Main holder = (Main) o;\n        holder.getNames();\n        new StringBuilder();\n    }\n}\n";
    let text = assist_on_selection(source, "holder.getNames()", "extract_variable").unwrap();
    assert!(
        text.contains("        Main holder = (Main) o;\n        List<String> names = holder.getNames();\n        new StringBuilder();\n"),
        "{text}"
    );
    let text = assist_on_selection(source, "new StringBuilder()", "extract_variable").unwrap();
    assert!(
        text.contains("        StringBuilder stringBuilder = new StringBuilder();\n"),
        "{text}"
    );

    // A statement that is an assignment or an increment, or that is not in a block, has no value
    // worth declaring or no place for the declaration.
    for (body, needle) in [
        ("int x = 0;\n        x = 1;", "x = 1"),
        ("int x = 0;\n        x++;", "x++"),
        ("if (o != null) toString();", "toString()"),
    ] {
        let source =
            format!("class Main {{\n    void f(Object o) {{\n        {body}\n    }}\n}}\n");
        assert!(
            assist_on_selection(&source, needle, "extract_variable").is_none(),
            "{body}"
        );
    }
    // A void call has nothing to declare.
    let source = "class Main {\n    void g() {}\n    void f() {\n        g();\n    }\n}\n";
    assert!(assist_on_selection(source, "g()", "extract_variable").is_none());
}

#[test]
fn assist_extract_variable_with_lambda_parameters() {
    // A lambda parameter used inside the statement is scoped to its lambda, which moves together
    // with the extracted expression.
    let source = "import java.util.List;\nclass Main {\n    static void use(long a, int b) {}\n    void f(List<String> names) {\n        names.stream().filter(n -> n.isEmpty()).count();\n        use(names.stream().filter(m -> m.isEmpty()).count(), 1);\n    }\n}\n";
    let text = assist_on_selection(
        source,
        "names.stream().filter(n -> n.isEmpty()).count()",
        "extract_variable",
    )
    .unwrap();
    assert!(
        text.contains("        long count = names.stream().filter(n -> n.isEmpty()).count();\n"),
        "{text}"
    );
    let text = assist_on_selection(
        source,
        "names.stream().filter(m -> m.isEmpty()).count()",
        "extract_variable",
    )
    .unwrap();
    assert!(
        text.contains("        long count = names.stream().filter(m -> m.isEmpty()).count();\n        use(count, 1);\n"),
        "{text}"
    );
    // Inside a lambda body the statement's own earlier declarations still can't be used.
    let source = "class Main {\n    void f() {\n        Runnable r = () -> {\n            int a = 1, b = a + 1;\n        };\n    }\n}\n";
    assert!(assist_on_selection(source, "a + 1", "extract_variable").is_none());
}

#[test]
fn assist_assign_statement_at_caret_to_a_new_local() {
    // Without a selection, a call or `new` statement under the caret (or right after its `;`)
    // becomes a declaration.
    for source in [
        "class Main {\n    void f() {\n        System.currentTimeMillis();$0\n    }\n}\n",
        "class Main {\n    void f() {\n        System.currentTi$0meMillis();\n    }\n}\n",
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "extract_variable").unwrap();
        assert!(
            text.contains("        long currentTimeMillis = System.currentTimeMillis();\n"),
            "{text}"
        );
    }
    // Assignments, void calls and statements outside a block are left alone.
    for body in [
        "int x = 0;\n        x = 1$0;",
        "System.out.println()$0;",
        "if (o != null) o.toString()$0;",
        "o.toString();\n        $0",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    void f(Object o) {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "extract_variable").is_none(), "{body}");
    }
}

#[test]
fn inlay_hints_for_var_and_literal_arguments() {
    let fx = fixture(
        r#"
class Main {
    static int clamp(int value, int limit) { return value; }
    void f(String s) {
        var trimmed = s.trim();
        var fresh = new StringBuilder();
        int x = clamp(5, -1);
        int y = clamp(x, x);
    }
}
"#,
    );
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    let hints = crate::inlay_hints::inlay_hints(&fx.db, file, None);
    let rendered: Vec<(String, &str)> = hints
        .iter()
        .map(|hint| {
            let offset = usize::from(hint.offset);
            let before = text[..offset]
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            (before.to_owned(), hint.label.as_str())
        })
        .collect();
    assert_eq!(
        rendered,
        [
            ("trimmed".to_owned(), ": String"),
            (String::new(), "value:"),
            (String::new(), "limit:"),
        ],
        "`new` 的类型显而易见、变量实参不需要提示"
    );
}

#[test]
fn inlay_hints_for_var_try_resources() {
    let fx = fixture(
        r#"
class Res implements AutoCloseable { public void close() {} }
class Main {
    static Res open() { return new Res(); }
    void f(Res held) throws Exception {
        try (var r = open(); var fresh = new Res(); held) {}
        try (var v = nothing(); var n = (null)) {}
    }
    static void nothing() {}
}
"#,
    );
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    let hints = crate::inlay_hints::inlay_hints(&fx.db, file, None);
    let rendered: Vec<(&str, &str)> = hints
        .iter()
        .map(|hint| {
            let offset = usize::from(hint.offset);
            let before = text[..offset]
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            (before, hint.label.as_str())
        })
        .collect();
    assert_eq!(
        rendered,
        [("r", ": Res")],
        "`new` 的资源类型显而易见，`void` / `null` 不提示"
    );
}

/// 选中 `needle` 后取指定的代码操作并应用。
fn assist_on_selection(source: &str, needle: &str, id: &str) -> Option<String> {
    assist_on_selection_nth(source, needle, id, 0)
}

/// 同上，取同一个 id 的第 `nth`（从 0 数）个：提取的"替换全部"变体排在单个之后。
fn assist_on_selection_nth(source: &str, needle: &str, id: &str, nth: usize) -> Option<String> {
    let fx = fixture(source);
    let start = source.find(needle).expect("fixture 里没有要选中的文本") as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + needle.len() as u32).into()),
    };
    let found = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .filter(|a| a.id == id)
        .nth(nth)?;
    Some(apply_change(&fx, &found.change).remove(0).1)
}

/// 选中 `needle` 后同一个 id 的代码操作有几个、带什么标题。
fn assist_labels_on_selection(source: &str, needle: &str, id: &str) -> Vec<String> {
    let fx = fixture(source);
    let start = source.find(needle).expect("fixture 里没有要选中的文本") as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + needle.len() as u32).into()),
    };
    crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .filter(|a| a.id == id)
        .map(|a| a.label)
        .collect()
}

#[test]
fn assist_inline_variable() {
    let fx = fixture(
        "class Main {\n    int f(int a, int b) {\n        int su$0m = a + b;\n        return sum * sum;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f(int a, int b) {\n        return (a + b) * (a + b);\n    }\n}\n"
    );

    // 被重新赋值的变量不能内联
    let fx = fixture(
        "class Main {\n    int f(int a) {\n        int x$0 = a;\n        x = x + 1;\n        return x;\n    }\n}\n",
    );
    assert!(assist(&fx, "inline_variable").is_none());
}

#[test]
fn assist_inline_variable_preserves_static_type_and_target_typing() {
    for (source, expected) in [
        ("class Main { String pick(Object o) { return \"Object\"; } String pick(String s) { return \"String\"; } String f() { Object v$0 = \"x\"; return pick(v); } }", "pick((Object) \"x\")"),
        ("class Main { int pick(long x) { return 1; } int pick(int x) { return 2; } int f() { long v$0 = 1; return pick(v); } }", "pick((long) 1)"),
        ("class Main { int pick(byte x) { return 1; } int pick(int x) { return 2; } int f() { byte v$0 = 1; return pick(v); } }", "pick((byte) 1)"),
        ("class Main { int pick(double x) { return 1; } int pick(float x) { return 2; } int f() { double v$0 = 1.0f; return pick(v); } }", "pick((double) 1.0f)"),
        ("class Main { boolean f() { Integer v$0 = 1000; return v == Integer.valueOf(1000); } }", "(Integer) 1000"),
        ("class Main { int pick(String x) { return 1; } int pick(Integer x) { return 2; } int f() { String v$0 = null; return pick(v); } }", "pick((String) null)"),
        ("class Main { String f() { Object v$0 = 1; return v.getClass().getName(); } }", "((Object) 1).getClass()"),
        ("class Main { int pick(Object x) { return 1; } int pick(Main x) { return 2; } int f() { Object v$0 = new Main(); return pick(v); } }", "pick((Object) new Main())"),
        ("class Box<T> {} class Main { static <T> Box<T> make() { return null; } Box<String> f() { Box<String> v$0 = make(); return v; } }", "return make();"),
        ("class Box<T> {} class Main { Box<String> f() { Box<String> v$0 = new Box<>(); return v; } }", "return new Box<>();"),
        ("class Box<T> {} class Main { static <T> Box<T> make() { return null; } Box<String> f() { Box<String> v$0 = (make()); return (v); } }", "return ((make()));"),
        ("class Box<T> {} class Main { static <T> Box<T> make() { return null; } Box<String> f() { Box<String> v$0 = make(); Box<String> other = v; return other; } }", "other = make();"),
        ("class Box<T> {} class Main { Box<String> f() { Box<String> other; Box<String> v$0 = new Box<>(); other = v; return other; } }", "other = new Box<>();"),
        ("class Main { Object f() { Object v$0 = \"x\"; return v; } }", "return \"x\";"),
        ("class Main { long f() { long v$0 = 1; return v; } }", "return 1;"),
        ("class Main { Integer f() { Integer v$0 = 1000; return v; } }", "return 1000;"),
        ("class Main { int f(Integer n) { int v$0 = n; return v; } }", "return n;"),
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "inline_variable").unwrap_or_else(|| panic!("{source}"));
        assert!(text.contains(expected), "{source}: {text}");
    }
    for source in [
        "class Box<T> {} class Main { static <T> Box<T> make() { return null; } Object f() { Box<String> v$0 = make(); return v; } }",
        "class Box<T> {} class Main { Object f() { Box<String> v$0 = new Box<>(); return v; } }",
        "class Box<T> {} class Main { Object f() { Box<String> v$0 = new Box< /* inferred */ >(); return v; } }",
        "class Box<T> {} class Main { static <T> Box<T> make() { return null; } Object f() { Box<String> v$0 = (make()); return v; } }",
        "class Box<T> {} class Main { Object f() { Box<String> v$0 = new Box<>(); var other = v; return other; } }",
        "class Main { boolean f() { Integer v$0 = 1000; return v == v; } }",
        "class Main { volatile String field; boolean f() { Object v$0 = field; return v == v; } }",
        "class Main { void side() {} int f(Integer n) { int v$0 = n; side(); return v; } }",
        "class Main { int f(Integer n, boolean flag) { int v$0 = n; return flag ? v : 0; } }",
        "class Main { int side() { return 1; } int pick(int a, int b) { return a+b; } int f(Integer n) { int v$0 = n; return pick(side(), v); } }",
        "class Main { int pick(Object x) { return 1; } int pick(String x) { return 2; } int f() { Object v$0 = \"x\"; { class Object {} return pick(v); } } }",
        "class Main { boolean f() { String v$0 = \"a\"; return (v + \"b\") == \"ab\"; } }",
        "class Main { boolean f() { String v$0 = \"a\"; return (v + v) == \"aa\"; } }",
        "class Main { int pick(int x) { return 1; } int pick(byte x) { return 2; } int f(boolean flag) { int v$0 = 1; return pick(flag ? v : (byte) 2); } }",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_variable").is_none(), "{source}");
    }
    for source in [
        "class Main { int pick(int x) { return 1; } int pick(long x) { return 2; } int f() { int v$0 = 1; return pick(v); } }",
        "class Main { String f() { String v$0 = \"x\"; return v; } }",
        "class Main { String f() { var v$0 = \"x\"; return v; } }",
        "class Main { int f() { int v$0 = 1 + 2; return v * v; } }",
        "class Box<T> {} class Main { Object f() { Box<String> v$0 = new Box<String>(); return v; } }",
        "class Box<T> {} class Main { static <T> Box<T> make() { return null; } Object f() { Box<String> v$0 = Main.<String>make(); return v; } }",
        "class Main { boolean f() { final String v$0 = \"a\"; return (v + \"b\") == \"ab\"; } }",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_variable").is_some(), "{source}");
    }
}

#[test]
fn assist_inline_variable_keeps_side_effects_once() {
    // 有副作用的初值用了两次、或者用在条件分支里：不能内联
    for body in [
        "int val$0ue = next();\n        return value + value;",
        "int val$0ue = next();\n        return flag ? value : 0;",
        "int val$0ue = next();\n        return flag && value > 0 ? 1 : 0;",
        "int val$0ue = next();\n        while (flag) { use(value); }\n        return 0;",
        "int val$0ue = next();\n        Runnable r = () -> use(value);\n        return 0;",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    boolean flag;\n    int next() {{ return 1; }}\n    void use(int v) {{}}\n    int f() {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "inline_variable").is_none(), "{body}");
    }

    // 只用一次、无条件求值：可以
    let fx = fixture(
        "class Main {\n    int next() { return 1; }\n    int f() {\n        int val$0ue = next();\n        return value + 1;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert!(text.contains("return next() + 1;"), "{text}");
}

#[test]
fn assist_inline_variable_rejects_changed_state_and_shadowed_names() {
    for source in [
        // 初值读的字段在使用前被改写
        "class Main {\n    int f;\n    int g(int v) {\n        int x$0 = f;\n        f = v;\n        return x;\n    }\n}\n",
        // 数组元素
        "class Main {\n    int g(int[] arr) {\n        int x$0 = arr[0];\n        arr[0] = 5;\n        return x;\n    }\n}\n",
        // 中间的调用可能改写字段
        "class Main {\n    int f;\n    void bump() { f++; }\n    int g() {\n        int x$0 = f;\n        bump();\n        return x;\n    }\n}\n",
        // 使用处在循环里，每一轮读到的字段值不同
        "class Main {\n    int f;\n    void g() {\n        int x$0 = f;\n        while (f < 10) { f += x; }\n    }\n}\n",
        // 调用的结果：中间读了它可能改写的字段
        "class Main {\n    int f;\n    int next() { return f++; }\n    int g() {\n        int x$0 = next();\n        int before = f;\n        return x + before;\n    }\n}\n",
        // 使用处有同名的局部变量遮蔽了初值里的字段
        "class Main {\n    int x = 1;\n    void f() {\n        int y$0 = x;\n        {\n            String x = \"s\";\n            int z = y;\n        }\n    }\n}\n",
        "class Main {\n    int x = 1;\n    void f() {\n        int y$0 = x;\n        java.util.function.IntUnaryOperator op = x -> x + y;\n    }\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_variable").is_none(), "{source}");
    }

    // 中间只改写局部变量、同名变量的作用域在使用处之前就结束了：仍然可以
    let fx = fixture(
        "class Main {\n    int f;\n    int g(int v) {\n        int x$0 = f;\n        int w = v + 1;\n        w++;\n        return x + w;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert!(text.contains("return f + w;"), "{text}");
    let fx = fixture(
        "class Main {\n    int x = 1;\n    int f() {\n        int y$0 = x;\n        {\n            String x = \"s\";\n        }\n        return y;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert!(text.contains("return x;"), "{text}");
}

#[test]
fn assist_inline_constant_rejects_known_nonconstant_fields() {
    for source in [
        "class Main {\n    static final Integer VA$0LUE = 1000;\n    boolean f() { Object a = VALUE; Object b = VALUE; return a == b; }\n}\n",
        "class Main {\n    static final Object VA$0LUE = \"x\";\n    int f() { return pick(VALUE); }\n    int pick(Object x) { return 1; }\n    int pick(String x) { return 2; }\n}\n",
        "class Main {\n    static class Holder {\n        static { System.out.print(\"init\"); }\n        static final String VA$0LUE = null;\n    }\n    String f() { return Holder.VALUE; }\n}\n",
        "class Main {\n    static final int VA$0LUE = Main.LATER;\n    static final int LATER = init();\n    static int init() { return 7; }\n    int f() { return VALUE; }\n}\n",
        "class Main {\n    static final Object KEY = \"x\";\n    static final String VA$0LUE = \"\" + KEY;\n    boolean f() { return VALUE == VALUE; }\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_constant").is_none(), "{source}");
    }
    for source in [
        "class Main {\n    static final double VA$0LUE = 1.0;\n    static final double SECOND = VALUE;\n}\n",
        "class Main {\n    static final String VA$0LUE = \"x\" + \"y\";\n    String f() { return VALUE; }\n}\n",
        "class Main {\n    static final int BASE = 10;\n    static final int VA$0LUE = BASE * 2;\n    int f() { return VALUE; }\n}\n",
    ] {
        assert!(assist(&fixture(source), "inline_constant").is_some(), "{source}");
    }
}

#[test]
fn assist_inline_constant_requires_an_unchanging_initializer() {
    for source in [
        // 初值读的是可变的静态字段
        "class Main {\n    static int counter = 1;\n    static final int LI$0MIT = counter;\n    int f() {\n        counter = 2;\n        return LIMIT;\n    }\n}\n",
        // final 数组的元素也会变
        "class Main {\n    static final int[] VALUES = {1};\n    static final int FI$0RST = VALUES[0];\n    int f() {\n        return FIRST;\n    }\n}\n",
        // 使用处的局部变量遮蔽了初值里的常量
        "class Main {\n    static final int BASE = 10;\n    static final int LI$0MIT = BASE;\n    int f() {\n        int BASE = 3;\n        return LIMIT + BASE;\n    }\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_constant").is_none(), "{source}");
    }

    let fx = fixture(
        "class Main {\n    static final int BASE = 10;\n    static final int LI$0MIT = BASE * 2;\n    int f() {\n        return LIMIT;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_constant").unwrap();
    assert!(text.contains("return BASE * 2;"), "{text}");
    assert!(!text.contains("LIMIT"), "{text}");
}

#[test]
fn assist_inline_constant_preserves_qualifier_evaluation() {
    for source in [
        "class Main {\n    static final int LI$0MIT = 10;\n    static Main next() { return null; }\n    int f() { return next().LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    int f(Main[] values) { return values[0].LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    Main value;\n    int f(Main other) { return other.value.LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    int f(Object other) { return ((Main) other).LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    static class Holder { static Main value; }\n    int f() { return Holder.value.LIMIT; }\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_constant").is_none(), "{source}");
    }

    for source in [
        "class Main {\n    static final int LI$0MIT = 10;\n    int f() { return Main.LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    int f() { return this.LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    int f(Main other) { return other.LIMIT; }\n}\n",
        "class Main {\n    static final int LI$0MIT = 10;\n    int f(Main other) { return (other).LIMIT; }\n}\n",
        "package p;\nclass Main {\n    static final int LI$0MIT = 10;\n    int f() { return p.Main.LIMIT; }\n}\n",
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "inline_constant").expect(source);
        assert!(text.contains("return 10;"), "{text}");
    }
}

#[test]
fn assist_extract_method_from_statements() {
    let source = "class Main {\n    int f(int a, int b) {\n        int sum = a + b;\n        int twice = sum * 2;\n        return twice + a;\n    }\n}\n";
    let text = assist_on_selection(
        source,
        "int sum = a + b;\n        int twice = sum * 2;",
        "extract_method",
    )
    .expect("两条语句可以提取");
    assert_eq!(
        text,
        "class Main {\n    int f(int a, int b) {\n        int twice = extracted(a, b);\n        return twice + a;\n    }\n\n    private int extracted(int a, int b) {\n        int sum = a + b;\n        int twice = sum * 2;\n        return twice;\n    }\n}\n"
    );
}

#[test]
fn assist_inline_constant_preserves_primitive_assignment_type() {
    for (ty, value, expected) in [
        ("long", "1", "(long) 1"),
        ("byte", "1", "(byte) 1"),
        ("short", "2", "(short) 2"),
        ("char", "65", "(char) 65"),
        ("float", "16777217", "(float) 16777217"),
        ("double", "1f", "(double) 1f"),
        ("long", "1 + 2", "(long) (1 + 2)"),
        ("long", "1L", "1L"),
        ("int", "1", "1"),
        ("char", "'A'", "'A'"),
    ] {
        let source = format!(
            "class Main {{\n    static final {ty} VA$0LUE = {value};\n    void f() {{ pick(VALUE); }}\n    void pick(long n) {{}}\n    void pick(int n) {{}}\n    void pick(float n) {{}}\n    void pick(double n) {{}}\n    void pick(char n) {{}}\n    void pick(byte n) {{}}\n    void pick(short n) {{}}\n}}\n"
        );
        let text = assist(&fixture(&source), "inline_constant").expect(&source);
        assert!(text.contains(&format!("pick({expected});")), "{text}");
    }

    let fx = fixture(
        "class Main {\n    static final long VA$0LUE = 1 + 2;\n    long f() { return VALUE * 4; }\n}\n",
    );
    let text = assist(&fx, "inline_constant").unwrap();
    assert!(text.contains("return ((long) (1 + 2)) * 4;"), "{text}");
}

#[test]
fn assist_extract_method_rejects_escaping_control_flow() {
    let source = "class Main {\n    int f(int a) {\n        if (a > 0) return 1;\n        return 2;\n    }\n}\n";
    assert!(assist_on_selection(source, "if (a > 0) return 1;", "extract_method").is_none());

    // 两个都要带出去的值
    let source = "class Main {\n    int f(int a) {\n        int x = a;\n        int y = a;\n        return x + y;\n    }\n}\n";
    assert!(
        assist_on_selection(source, "int x = a;\n        int y = a;", "extract_method").is_none()
    );
}

#[test]
fn assist_extract_method_from_expression_in_static_method() {
    let source =
        "class Main {\n    static int f(int a, int b) {\n        return a * b + 1;\n    }\n}\n";
    let text = assist_on_selection(source, "a * b", "extract_method").unwrap();
    assert!(text.contains("return extracted(a, b) + 1;"), "{text}");
    assert!(
        text.contains(
            "    private static int extracted(int a, int b) {\n        return a * b;\n    }"
        ),
        "{text}"
    );
}

#[test]
fn assist_introduce_parameter_guards_explicit_conditional_mutations() {
    for (source, selection) in [
        ("class Main { static int count; private static int f(boolean run) { if (run) return ++count; return 0; } int call() { return f(false); } }", "++count"),
        ("class Main { static int count; private static int f(int n) { int sum = 0; for (int i=0; i<n; i++) sum += ++count; return sum; } int call() { return f(3); } }", "++count"),
        ("class Main { static int count; private static int f() { try { return ++count; } finally {} } int call() { return f(); } }", "++count"),
        ("class Main { static int count; private static boolean f(boolean run) { return run && ++count > 0; } boolean call() { return f(false); } }", "++count"),
        ("class Main { static int count; private static int f(boolean run) { if (!run) return 0; return ++count; } int call() { return f(false); } }", "++count"),
        ("class Main { static int count; private static int f() { int old = count; return old + ++count; } int call() { return f(); } }", "++count"),
        ("class Main { static int count; private static int f() { count++; return ++count; } int call() { return f(); } }", "++count"),
    ] {
        assert!(assist_on_selection(source, selection, "introduce_parameter").is_none(), "{source}");
    }
    for source in [
        "class Main { static int count; private static int f() { return ++count; } int call() { return f(); } }",
        "class Main { static int count, other; private static int f() { int old = other; return old + ++count; } int call() { return f(); } }",
    ] {
        assert!(assist_on_selection(source, "++count", "introduce_parameter").is_some(), "{source}");
    }
}

#[test]
fn assist_introduce_parameter_keeps_unknown_method_effects_available() {
    // Introducing a parameter intentionally moves evaluation to the caller.
    // Unknown method effects must not suppress this user-requested refactoring.
    for (source, selection) in [
        ("import java.util.List; class Main { static class Log { void info(String s) {} } static Log log = new Log(); private void report(List<String> items) { log.info(\"start\"); int count = items.size(); } void call(List<String> items) { report(items); } }", "items.size()"),
        ("class Main { static boolean verbose; static class User { String name() { return \" A \"; } } private String title(User user) { if (verbose) return user.name().trim(); return \"\"; } String call(User user) { return title(user); } }", "user.name().trim()"),
        ("class Main { static int count; static int tick () { return ++count; } private static int f(boolean run) { if (run) return tick(); return 0; } int call() { return f(false); } }", "tick()"),
        ("class Main { static int count; static int tick () { return ++count; } private static int f(int n) { int sum=0; for (int i=0;i<n;i++) sum+=tick(); return sum; } int call() { return f(3); } }", "tick()"),
        ("class Main { private static int f(int divisor) { try { return 1 / divisor; } catch (ArithmeticException ignored) { return 0; } } int call() { return f(0); } }", "1 / divisor"),
        ("class Main { private static int f(boolean run) { if (run) return 42; return 0; } int call() { return f(false); } }", "42"),
        ("class Main { static int count; static void log() {} private static int f() { log(); return count * 2; } int call() { return f(); } }", "count * 2"),
    ] {
        assert!(assist_on_selection(source, selection, "introduce_parameter").is_some(), "{source}");
    }
}

#[test]
fn assist_introduce_parameter_does_not_move_matching_field_reads_before_writes() {
    for (source, selection) in [
        ("class Main { static int count; private static int f() { count++; return count * 2; } int call() { return f(); } }", "count * 2"),
        ("class Main { static int count; private static int f() { Main.count = 3; return count * 2; } int call() { return f(); } }", "count * 2"),
        ("class Main { int value; private static int f(Main box) { (box.value)++; return box.value * 2; } int call(Main box) { return f(box); } }", "box.value * 2"),
        ("class Main { static int count; private static int f(boolean run) { if (run) { count++; return count * 2; } return 0; } int call() { return f(true); } }", "count * 2"),
    ] {
        assert!(assist_on_selection(source, selection, "introduce_parameter").is_none(), "{source}");
    }
    for (source, selection) in [
        ("class Main { static int count; private static int f() { int local = 1; local++; return count + 1; } int call() { return f(); } }", "count + 1"),
        ("class Main { static int count, other; private static int f() { other++; return count + 1; } int call() { return f(); } }", "count + 1"),
        ("class Main { int value; private static int f(Main a, Main b) { a.value++; return b.value * 2; } int call(Main a, Main b) { return f(a,b); } }", "b.value * 2"),
        ("class Main { static int count; private static int f() { Runnable r = () -> count++; return count + 1; } int call() { return f(); } }", "count + 1"),
        ("class Main { static int count; private static int f(boolean run) { if (run) { count++; return 0; } return count + 1; } int call() { return f(false); } }", "count + 1"),
    ] {
        assert!(assist_on_selection(source, selection, "introduce_parameter").is_some(), "{source}");
    }
}

#[test]
fn assist_introduce_parameter_does_not_create_duplicate_overload() {
    let source = "class Main { private static int f(int a) { return a + 1; } private static int f(int a, int b) { return a + b; } int call() { return f(4); } }";
    assert!(assist_on_selection(source, "a + 1", "introduce_parameter").is_none());
    let source = "class Main { private static int f(int a) { return a + 1; } private static int f(int a, int b, int c) { return a + b + c; } int call() { return f(4); } }";
    assert!(assist_on_selection(source, "a + 1", "introduce_parameter").is_some());
}

#[test]
fn assist_extract_constant() {
    let source = "class Main {\n    int f(int a) {\n        return a * 1024;\n    }\n}\n";
    let text = assist_on_selection(source, "1024", "extract_constant").unwrap();
    assert!(text.contains("return a * EXTRACTED;"), "{text}");
    assert!(
        text.contains("    private static final int EXTRACTED = 1024;\n}"),
        "{text}"
    );
    assert!(assist_on_selection(source, "a * 1024", "extract_constant").is_none());
}

#[test]
fn assist_extract_constant_replace_all_occurrences() {
    let source =
        "class Main {\n    int f(int a) {\n        return a + 1024 + 1024 * 1024;\n    }\n}\n";
    let labels = assist_labels_on_selection(source, "1024", "extract_constant");
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(
        labels[1].contains('3') && (labels[1].contains("全部") || labels[1].contains("all")),
        "替换全部的标题带出现次数: {labels:?}"
    );
    let text = assist_on_selection_nth(source, "1024", "extract_constant", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f(int a) {\n        return a + EXTRACTED + EXTRACTED * EXTRACTED;\n    }\n\n    private static final int EXTRACTED = 1024;\n}\n"
    );
}

#[test]
fn assist_extract_constant_avoids_shadowed_name() {
    let source = "class Main {\n    int f() {\n        int EXTRACTED = 1;\n        return EXTRACTED + 1024 + 1024;\n    }\n}\n";
    let labels = assist_labels_on_selection(source, "1024", "extract_constant");
    assert!(!labels.is_empty());
    let text = assist_on_selection(source, "1024", "extract_constant").unwrap();
    assert!(
        text.contains("return EXTRACTED + EXTRACTED_2 + 1024;"),
        "{text}"
    );
    assert!(
        text.contains("private static final int EXTRACTED_2 = 1024;"),
        "{text}"
    );
    let all = assist_on_selection_nth(source, "1024", "extract_constant", 1).unwrap();
    assert!(
        all.contains("return EXTRACTED + EXTRACTED_2 + EXTRACTED_2;"),
        "{all}"
    );
}

#[test]
fn assist_concat_to_format_preserves_string_conversion_semantics() {
    let source = r#"class Main {
        String f(int n, Object value, Object[] array) {
            return "n=" + n + ":" + value + ":" + array;
        }
    }"#;
    let text = assist_on_selection(source, "\"n=\"", "concat_to_format").unwrap();
    assert!(text.contains("java.util.Locale.ROOT"), "{text}");
    assert!(
        text.contains("String.valueOf((java.lang.Object) (value))"),
        "{text}"
    );
    assert!(
        text.contains("String.valueOf((java.lang.Object) (array))"),
        "{text}"
    );

    let escaped = r#"class Main { String f(String value) { return "\045 " + value; } }"#;
    let text = assist_on_selection(escaped, "\"\\045 \"", "concat_to_format").unwrap();
    assert!(text.contains("String.format(\"%% %s\", value)"), "{text}");

    let constant = r#"class Main { static final int N = 2; String f() { return "n=" + N; } }"#;
    assert!(assist_on_selection(constant, "\"n=\"", "concat_to_format").is_none());

    let shadowed = r#"class String {} class Main {
        java.lang.String f(int n) { return "n=" + n; }
    }"#;
    let text = assist_on_selection(shadowed, "\"n=\"", "concat_to_format").unwrap();
    assert!(
        text.contains("java.lang.String.format(java.util.Locale.ROOT"),
        "{text}"
    );
    let package_shadowed = r#"class Main {
        String f(int n, Object java) { return "n=" + n; }
    }"#;
    assert!(assist_on_selection(package_shadowed, "\"n=\"", "concat_to_format").is_none());

    let local_constant = r#"class Main { String f() { final int N = 2; return "n=" + N; } }"#;
    assert!(assist_on_selection(local_constant, "\"n=\"", "concat_to_format").is_none());
    let runtime_local =
        r#"class Main { String f(int count) { final int n=count; return "n=" + n; } }"#;
    let text = assist_on_selection(runtime_local, "\"n=\"", "concat_to_format").unwrap();
    assert!(text.contains("java.util.Locale.ROOT"), "{text}");

    let octal_boundary = r#"class Main { String f(String value) { return "\1" + "2" + value; } }"#;
    let text = assist_on_selection(octal_boundary, "\"\\1\"", "concat_to_format").unwrap();
    assert!(
        text.contains(r#"String.format("\0012%s", value)"#),
        "{text}"
    );

    let inherited_string = r#"class Parent { Object String; } class Main extends Parent {
        java.lang.String f(int n) { return "n=" + n; }
    }"#;
    let text = assist_on_selection(inherited_string, "\"n=\"", "concat_to_format").unwrap();
    assert!(
        text.contains("java.lang.String.format(java.util.Locale.ROOT"),
        "{text}"
    );
    let inherited_java = r#"class Parent { Object java; } class Main extends Parent {
        String f(int n) { return "n=" + n; }
    }"#;
    assert!(assist_on_selection(inherited_java, "\"n=\"", "concat_to_format").is_none());
    let mut chain = String::from("class Main { String f() { final double d0=0x1p0;");
    for i in 1..=28 {
        chain.push_str(&format!("final double d{i}=d{}+d{};", i - 1, i - 1));
    }
    chain.push_str(r#"return "n=" + d28; } }"#);
    assert!(assist_on_selection(&chain, "\"n=\"", "concat_to_format").is_none());

    let unrelated = r#"class Other { Object java; Object String; } class Main {
        String f(int n) { return "n=" + n; }
    }"#;
    let text = assist_on_selection(unrelated, "\"n=\"", "concat_to_format").unwrap();
    assert!(
        text.contains("return String.format(java.util.Locale.ROOT"),
        "{text}"
    );
}

#[test]
fn assist_extract_constant_does_not_hide_inherited_fields() {
    let source = "class Base { public static int EXTRACTED = 7; }\nclass Main extends Base {\n    static int f() { return 1 + 2; }\n}\nclass Other { int v = Main.EXTRACTED; }\n";
    let text = assist_on_selection(source, "1 + 2", "extract_constant").unwrap();
    assert!(text.contains("return EXTRACTED_2;"), "{text}");
    assert!(
        text.contains("private static final int EXTRACTED_2 = 1 + 2;"),
        "{text}"
    );
    assert!(text.contains("Main.EXTRACTED;"), "{text}");
}

#[test]
fn assist_extract_constant_preserves_initialization_order() {
    for source in [
        "class Main {\n    static int x = 1 + 2;\n}\n",
        "class Main {\n    static int x;\n    static { x = 1 + 2; }\n}\n",
    ] {
        let text = assist_on_selection(source, "1 + 2", "extract_constant").unwrap();
        let field = text
            .find("private static final int EXTRACTED = 1 + 2;")
            .unwrap();
        let usage = text.find("x = EXTRACTED;").unwrap();
        assert!(
            field < usage || text.contains("x = Main.EXTRACTED;"),
            "{text}"
        );
    }
}

#[test]
fn assist_extract_constant_requires_non_abrupt_constant_expression() {
    let source = "class Main { int f(boolean fail) { if (fail) return 1 / 0; return 0; } }";
    assert!(assist_on_selection(source, "1 / 0", "extract_constant").is_none());
    let source = "class Main { double f() { return 1.0 / 0.0; } }";
    let text = assist_on_selection(source, "1.0 / 0.0", "extract_constant").unwrap();
    assert!(
        text.contains("private static final double EXTRACTED = 1.0 / 0.0;"),
        "{text}"
    );
}

#[test]
fn assist_extract_constant_qualifies_shadowed_string_type() {
    for source in [
        "class String {} class Main { Object f() { return \"string\"; } }",
        "class Main<String> { Object f() { return \"string\"; } }",
    ] {
        let text = assist_on_selection(source, "\"string\"", "extract_constant").unwrap();
        assert!(
            text.contains("private static final java.lang.String EXTRACTED = \"string\";"),
            "{text}"
        );
    }
}

#[test]
fn assist_introduce_parameter_preserves_argument_evaluation_order() {
    for source in [
        "class Main { private static int f(int a, int b) { return a + 1; } int call() { int x = 1; return f(x, x++); } }",
        "class Main { private static int f(int a, int b) { return a + 1; } int call() { int x = 1; return f(x, (x)++); } }",
        "class Main { private static int f(int a, int b) { return a + 1; } int call() { int x = 1; return f(x, x = 7); } }",
        "class Main { private static int f(int a, int b) { return a + 1; } static int g(int n) { return n; } int call() { int x = 1; return f(x, g(++x)); } }",
        "class Main { static int value = 1; private static int f(int a, int b) { return a + 1; } int call() { return f(value, Main.value++); } }",
        "class Main { int value = 1; private int f(int a, int b) { return a + 1; } int call() { return f(value, this.value = 7); } }",
        "class Main { int value = 1; private static int f(int a, int b) { return a + 1; } int call(Main box) { return f(box.value, ++box.value); } }",
        "class Main { static int[] values = {1}; private static int f(int a, int b) { return a + 1; } int call() { return f(values[0], values[0]++); } }",
    ] {
        assert!(assist_on_selection(source, "a + 1", "introduce_parameter").is_none(), "{source}");
    }
}

#[test]
fn assist_introduce_parameter_keeps_opaque_calls_and_unrelated_writes_available() {
    // Introducing a parameter intentionally substitutes arguments. Unknown
    // effects of later calls or allocations should not hide the assist.
    for source in [
        "class Main { static int value = 1; static int mutate() { value = 7; return 0; } private static int f(int a, int b) { return a + 1; } int call() { return f(value, mutate()); } }",
        "class Main { static int[] values = {1}; static int mutate() { values[0] = 7; return 0; } private static int f(int a, int b) { return a + 1; } int call() { return f(values[0], mutate()); } }",
        "class Main { static int count; static int mutate() { return ++count; } private static int f(int a, int b) { return a + 1; } int call() { int x = 1; return f(x, mutate()); } }",
        "import java.util.List; class Main { int title=1; private int render(int a, int b) { return a + 1; } int call(List<String> items) { return render(title, items.size()); } }",
        "import java.util.Date; class Main { int name=1; private int save(int a, Date b) { return a + 1; } int call() { return save(name, new Date()); } }",
        "class Main { private static int f(int a, int b) { return a + 1; } int call() { int x = 1; int y=0; return f(x, y++); } }",
        "class Main { static int value = 1; static int other; private static int f(int a, int b) { return a + 1; } int call() { return f(value, other++); } }",
        "class Main { int value = 1; private static int f(int a, int b) { return a + 1; } int call(Main x, Main y) { return f(x.value, y.value++); } }",
        "class Main { static int value = 1; private static int f(int a, Runnable b) { return a + 1; } int call() { return f(value, () -> value++); } }",
        "class Main { static int value = 1; private static int f(int a, int b) { return a + 1; } int call() { return f(value, 0); } }",
    ] {
        assert!(assist_on_selection(source, "a + 1", "introduce_parameter").is_some(), "{source}");
    }
}

#[test]
fn assist_extract_variable_replace_all_method_calls() {
    let source = "class Main {\n    int calc(int x) { return x * 2; }\n    int f(int n) {\n        return calc(n) + calc(n);\n    }\n}\n";
    let text = assist_on_selection_nth(source, "calc(n)", "extract_variable", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int calc(int x) { return x * 2; }\n    int f(int n) {\n        int calc = calc(n);\n        return calc + calc;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_respects_resolution() {
    // 嵌套块里的 `value` 是局部变量，块外的两个 `value` 是字段：只替换解析到同一字段的那些。
    let source = "class Main {\n    int f() {\n        int result = value;\n        {\n            int value = 1;\n            result += value;\n        }\n        result += value;\n        return result;\n    }\n    int value;\n}\n";
    let text = assist_on_selection_nth(source, "value", "extract_variable", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f() {\n        int extracted = value;\n        int result = extracted;\n        {\n            int value = 1;\n            result += value;\n        }\n        result += extracted;\n        return result;\n    }\n    int value;\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_from_later_occurrence() {
    // #11892：选中的是后面的一处时，"替换全部"也要像 IDEA 一样从第一处算起，声明放在第一处之前。
    let source = "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = ctx.req().a();\n        if (c) {\n            x += ctx.req().b();\n        }\n        return x + ctx.req().a();\n    }\n}\n";
    let fx = fixture(source);
    let start = source.rfind("ctx.req()").unwrap() as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + "ctx.req()".len() as u32).into()),
    };
    let found: Vec<_> = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .filter(|a| a.id == "extract_variable")
        .collect();
    let labels: Vec<_> = found.iter().map(|a| a.label.clone()).collect();
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(labels[1].contains('3'), "{labels:?}");
    assert_eq!(
        apply_change(&fx, &found[1].change).remove(0).1,
        "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        Req req = ctx.req();\n        int x = req.a();\n        if (c) {\n            x += req.b();\n        }\n        return x + req.a();\n    }\n}\n"
    );
    // 只替换这一处的变体不变：声明仍放在选中这处所在的语句之前。
    assert_eq!(
        apply_change(&fx, &found[0].change).remove(0).1,
        "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = ctx.req().a();\n        if (c) {\n            x += ctx.req().b();\n        }\n        Req req = ctx.req();\n        return x + req.a();\n    }\n}\n"
    );
}

/// 选中 `needle` 的第 `index` 处（从 0 数）后，各个 `extract_variable` 变体的标题和结果。
fn extract_variable_at(source: &str, needle: &str, index: usize) -> Vec<(String, String)> {
    let fx = fixture(source);
    let start = source
        .match_indices(needle)
        .nth(index)
        .expect("没有这一处")
        .0 as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + needle.len() as u32).into()),
    };
    crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .filter(|a| a.id == "extract_variable")
        .map(|a| (a.label.clone(), apply_change(&fx, &a.change).remove(0).1))
        .collect()
}

#[test]
fn assist_extract_variable_replace_all_same_from_every_occurrence() {
    // 选哪一处（包括嵌套块里的那处）"替换全部"的结果都一样。
    let source = "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = ctx.req().a();\n        x += ctx.req().b();\n        if (c) {\n            x += ctx.req().b();\n        }\n        return x + ctx.req().a();\n    }\n}\n";
    let expected = "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        Req req = ctx.req();\n        int x = req.a();\n        x += req.b();\n        if (c) {\n            x += req.b();\n        }\n        return x + req.a();\n    }\n}\n";
    for index in 0..4 {
        let variants = extract_variable_at(source, "ctx.req()", index);
        assert_eq!(variants.len(), 2, "第 {index} 处: {variants:?}");
        assert!(variants[1].0.contains('4'), "第 {index} 处: {variants:?}");
        assert_eq!(variants[1].1, expected, "第 {index} 处");
    }
}

#[test]
fn assist_extract_variable_replace_all_not_hoisted_out_of_branch() {
    // 第一处在 if 分支里：声明不能提到 if 之前（那样就不是有条件地求值了），从选中处算起。
    let source = "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = 0;\n        if (c) {\n            x = ctx.req();\n        }\n        x += ctx.req();\n        return x + ctx.req();\n    }\n}\n";
    for index in 1..3 {
        let variants = extract_variable_at(source, "ctx.req()", index);
        assert_eq!(variants.len(), 2, "第 {index} 处: {variants:?}");
        assert_eq!(
            variants[1].1,
            "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = 0;\n        if (c) {\n            x = ctx.req();\n        }\n        int req = ctx.req();\n        x += req;\n        return x + req;\n    }\n}\n",
            "第 {index} 处"
        );
    }
}

#[test]
fn assist_extract_variable_replace_all_not_across_earlier_write() {
    // 前面那处与选中处之间改了 `ctx`：从前面那处提取的值不能替换选中处。
    let source = "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, Ctx other) {\n        int x = ctx.req();\n        ctx = other;\n        x += ctx.req();\n        return x + ctx.req();\n    }\n}\n";
    for index in 1..3 {
        let variants = extract_variable_at(source, "ctx.req()", index);
        assert_eq!(variants.len(), 2, "第 {index} 处: {variants:?}");
        assert_eq!(
            variants[1].1,
            "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, Ctx other) {\n        int x = ctx.req();\n        ctx = other;\n        int req = ctx.req();\n        x += req;\n        return x + req;\n    }\n}\n",
            "第 {index} 处"
        );
    }
}

#[test]
fn assist_extract_variable_replace_all_with_whole_statement_occurrence() {
    // 有一处本身就是整条语句（`ctx.req();`）：替换成名字就不是合法的语句了。
    let source = "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx) {\n        ctx.req();\n        int x = ctx.req();\n        return x + ctx.req();\n    }\n}\n";
    for index in 1..3 {
        for (label, text) in extract_variable_at(source, "ctx.req()", index) {
            assert!(
                !text.contains("        req;\n"),
                "第 {index} 处 {label}: {text}"
            );
        }
    } // 选最后一处：声明放在 `int x` 那条语句前面，跳过整条语句那一处
    let variants = extract_variable_at(source, "ctx.req()", 2);
    assert_eq!(
        variants[1].1,
        "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx) {\n        ctx.req();\n        int req = ctx.req();\n        int x = req;\n        return x + req;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_stops_at_writes() {
    // 字段在两次出现之间被重新赋值：后面那次不能换成第一次提取的值。
    let source = "class Main {\n    int f() {\n        int result = value + value;\n        value = 2;\n        return result + value;\n    }\n    int value;\n}\n";
    let text = assist_on_selection_nth(source, "value", "extract_variable", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f() {\n        int extracted = value;\n        int result = extracted + extracted;\n        value = 2;\n        return result + value;\n    }\n    int value;\n}\n"
    );
}

#[test]
fn assist_extract_single_occurrence_has_no_replace_all_variant() {
    let source = "class Main {\n    int f(int a) {\n        return a * 1024;\n    }\n}\n";
    assert_eq!(
        assist_labels_on_selection(source, "1024", "extract_constant").len(),
        1
    );
    assert_eq!(
        assist_labels_on_selection(source, "a * 1024", "extract_variable").len(),
        1
    );
}

#[test]
fn assist_extract_field_keeps_local_dependent_evaluation_at_the_original_site() {
    for (source, selected, expected) in [
        (
            "class Main {\n    int count;\n    boolean tick(int n) { count++; return n > 0; }\n    boolean f(boolean enabled, int n) { return enabled && tick(n); }\n}\n",
            "tick(n)",
            "return enabled && (this.tick = tick(n));",
        ),
        (
            "class Main {\n    int f(int n) {\n        int count = 0;\n        while (n < 3) { n++; count++; }\n        return count;\n    }\n}\n",
            "n < 3",
            "while ((this.extracted = n < 3))",
        ),
        (
            "class Main {\n    int sum(int a, int b) { return 10 * a + b; }\n    int f(int n) { return sum(n++, n * 2); }\n}\n",
            "n * 2",
            "return sum(n++, (this.extracted = n * 2));",
        ),
        (
            "class Main {\n    int f() { int a = 1, b = a + 1; return b; }\n}\n",
            "a + 1",
            "int a = 1, b = (this.extracted = a + 1);",
        ),
        (
            "class Main {\n    static int extracted;\n    static int f(int extracted2, int n) { return n++ + n * 2; }\n}\n",
            "n * 2",
            "return n++ + (extracted3 = n * 2);",
        ),
        (
            "class Main {\n    int tick(int n) { return n + 1; }\n    void f(int n) { if (n > 0) tick(n); }\n}\n",
            "tick(n)",
            "if (n > 0) this.tick = tick(n);",
        ),
        (
            "class Main {\n    int tick(int n) { return n + 1; }\n    void f(int n) { for (; n < 3; tick(n)) { n++; } }\n}\n",
            "tick(n)",
            "for (; n < 3; this.tick = tick(n))",
        ),
    ] {
        let edited = assist_on_selection(source, selected, "extract_field").expect(source);
        assert!(edited.contains(expected), "{edited}");
    }

    let source = "class Base { Base(int n) {} }\nclass Main extends Base {\n    Main(int a) { super(a + 1); }\n}\n";
    assert!(assist_on_selection(source, "a + 1", "extract_field").is_none());

    // A reference/target-typed value must not be moved out of its conditional
    // context or assigned to a field under a different target type.
    let source = "class Main {\n    String get(String s) { return s.trim(); }\n    String f(boolean enabled, String s) { return enabled ? get(s) : \"\"; }\n}\n";
    assert!(assist_on_selection(source, "get(s)", "extract_field").is_none());

    let source = "class Main {\n    String f(String s) { return s.trim(); }\n}\n";
    assert!(assist_on_selection(source, "s.trim()", "extract_field").is_some());

    let source = "class Main {\n    int base = 3;\n    int f(int a) {\n        int total = a * base;\n        return total;\n    }\n}\n";
    let edited = assist_on_selection(source, "a * base", "extract_field").unwrap();
    assert!(
        edited.contains("this.extracted = a * base;\n        int total = extracted;"),
        "{edited}"
    );

    let source =
        "class Main {\n    int tick(int n) { return n + 1; }\n    void f(int a) { tick(a); }\n}\n";
    let edited = assist_on_selection(source, "tick(a)", "extract_field").unwrap();
    assert!(edited.contains("this.tick = tick(a);"), "{edited}");
}

#[test]
fn assist_extract_field_preserves_boolean_flow_scope_and_definite_assignment() {
    let escaping = "class Main { boolean f(boolean enabled, Object o) { return enabled && o instanceof String s && s.length() > 0; } }";
    assert!(assist_on_selection(escaping, "o instanceof String s", "extract_field").is_none());

    let conditional_write = "class Main { boolean f(boolean enabled, int n) { boolean a; if (enabled && (n > 0 && (a = true))) return a; return false; } }";
    assert!(
        assist_on_selection(conditional_write, "n > 0 && (a = true)", "extract_field").is_none()
    );

    let internal_pattern = "class Main { boolean f(boolean enabled, Object o) { return enabled && (o instanceof String s && s.length() > 0); } }";
    let edited = assist_on_selection(
        internal_pattern,
        "o instanceof String s && s.length() > 0",
        "extract_field",
    )
    .unwrap();
    assert!(
        edited.contains("(this.extracted = o instanceof String s && s.length() > 0)"),
        "{edited}"
    );

    let initialized = "class Main { boolean f(boolean enabled, int n) { boolean a = false; if (enabled && (n > 0 && (a = true))) return a; return false; } }";
    let edited = assist_on_selection(initialized, "n > 0 && (a = true)", "extract_field").unwrap();
    assert!(
        edited.contains("(this.extracted = n > 0 && (a = true))"),
        "{edited}"
    );

    let poly_switch = "class Main { Object take(int x, Object o) { return o; } Object f(int n) { return take(n, switch (n) { case 0 -> 1; default -> 2L; }); } }";
    // A switch is not independently proven target-free by the assist; do not
    // guess a new assignment target from the inferred merged branch type.
    assert!(assist_on_selection(
        poly_switch,
        "switch (n) { case 0 -> 1; default -> 2L; }",
        "extract_field"
    )
    .is_none());

    let standalone_switch = "class Main { long f(long lhs, int n) { return lhs + switch (n) { case 0 -> 1; default -> 2L; }; } }";
    let edited = assist_on_selection(
        standalone_switch,
        "switch (n) { case 0 -> 1; default -> 2L; }",
        "extract_field",
    )
    .unwrap();
    assert!(edited.contains("(this.extracted = switch (n)"), "{edited}");

    let numeric = "class Main { int f(boolean b, int n) { return n + (b ? n : 2); } }";
    let edited = assist_on_selection(numeric, "b ? n : 2", "extract_field").unwrap();
    assert!(edited.contains("(this.extracted = b ? n : 2)"), "{edited}");
}

#[test]
fn assist_extract_field_does_not_hide_existing_field_bindings() {
    let source = "class Parent { int extracted3 = 7; }\nclass Main extends Parent {\n    int extracted = 1;\n    int f(int extracted2, int n) { return n * 2; }\n    int other() { return extracted3; }\n}\n";
    let edited = assist_on_selection(source, "n * 2", "extract_field").unwrap();
    assert!(edited.contains("this.extracted4 = n * 2;"), "{edited}");
    assert!(edited.contains("return extracted4;"), "{edited}");
    assert!(!edited.contains("private int extracted3;"), "{edited}");

    // Whole statement: the original action already qualifies the assignment,
    // so an otherwise unused parameter does not reserve the field's name.
    let source = "class Parent { int extracted3 = 7; }\nclass Main extends Parent {\n    int extracted = 1;\n    int getExtracted(int n) { return n * 2; }\n    void f(int extracted2, int n) { getExtracted(n); }\n    int other() { return extracted3; }\n}\n";
    let edited = assist_on_selection(source, "getExtracted(n)", "extract_field").unwrap();
    assert!(
        edited.contains("this.extracted2 = getExtracted(n);"),
        "{edited}"
    );

    // The unqualified static assignment must avoid the parameter, inherited
    // field, and an outer field referenced from another method of the class.
    let source = "class Parent { static int extracted3 = 7; }\nclass Outer {\n    static int extracted4 = 8;\n    static class Main extends Parent {\n        static int extracted = 1;\n        static int f(int extracted2, int n) { return n++ + n * 2; }\n        static int other() { return extracted3 + extracted4; }\n    }\n}\n";
    let edited = assist_on_selection(source, "n * 2", "extract_field").unwrap();
    assert!(
        edited.contains("return n++ + (extracted5 = n * 2);"),
        "{edited}"
    );
}

#[test]
fn assist_extract_field_replace_all_occurrences() {
    let source = "class Main {\n    int f() {\n        return size() + size();\n    }\n    int size() { return 1; }\n}\n";
    let text = assist_on_selection_nth(source, "size()", "extract_field", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    private final int size = size();\n\n    int f() {\n        return size + size;\n    }\n    int size() { return 1; }\n}\n"
    );
}

#[test]
fn assist_remove_unused_keeps_initializer_statements_in_blocks() {
    for source in [
        "class Main { private int sp$0are = init(); int init() { return 1; } }",
        "class Main { private static final Object sp$0are = new Object(); }",
    ] {
        assert!(
            assist(&fixture(source), "remove_unused").is_none(),
            "{source}"
        );
    }
    let fx = fixture("class Main { void f() { Object sp$0are = new Object(); } }");
    let text = assist(&fx, "remove_unused").unwrap();
    assert!(text.contains("void f() { new Object(); }"), "{text}");
}

#[test]
fn assist_remove_unused_parameter() {
    let fx = fixture(
        r#"
//- /Util.java
class Util {
    static int twice(int value, int unu$0sed) { return value * 2; }
}
//- /Main.java
class Main { int f() { return Util.twice(1, 2) + Util.twice(3, 4); } }
"#,
    );
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let found = crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .find(|a| a.id == "remove_unused_parameter")
        .expect("未使用的形参可以删除");
    let files = apply_change(&fx, &found.change);
    assert!(
        files
            .iter()
            .any(|(_, t)| t.contains("static int twice(int value) {")),
        "{files:?}"
    );
    assert!(
        files
            .iter()
            .any(|(_, t)| t.contains("Util.twice(1) + Util.twice(3)")),
        "{files:?}"
    );
}

#[test]
fn remove_unused_parameter_preserves_argument_side_effects_and_overloads() {
    for source in [
        "class Main { private int f(int unused) { return 7; } int g(int x) { return f(x++); } }",
        "class Main { private int f(int unused) { return 7; } int g(int x) { return f(--x); } }",
        "class Main { private int f(int unused) { return 7; } int g(int x) { return f(x = 2); } }",
        "class Main { int side() { return 3; } private int f(int unused) { return 7; } int g() { return f(side()); } }",
        "class Main { private int f(Object unused) { return 7; } int g() { return f(new Object()); } }",
        r#"class Main { private int f(String unused) { return 7; } int g(Object obj) { return f("v=" + obj); } }"#,
        "class Main { private int f(int unused) { return 7; } private int f() { return 8; } int g() { return f(0); } }",
        "class Main { private int f(int unused) { return 7; } private int f(String... values) { return 8; } int g() { return f(0); } }",
    ] {
        assert!(assist_on_selection(source, "unused", "remove_unused_parameter").is_none(), "{source}");
    }
    for source in [
        "class Main { private int f(int unused) { return 7; } int g(int n) { return f(1 / n); } }",
        "class Main { int value; private int f(int unused) { return 7; } int g(Main obj) { return f(obj.value); } }",
        "class Main { private int f(int unused) { return 7; } int g(int[] a) { return f(a[0]); } }",
        "class Main { private int f(int unused) { return 7; } int g(Integer boxed) { return f(boxed); } }",
        "class Main { private int f(int unused) { return 7; } int g(Integer boxed) { return f(boxed + 1); } }",
        "class Main { private int f(String unused) { return 7; } int g(Object obj) { return f((String) obj); } }",
        "class Main { private int f(int unused) { return 7; } int g(int[] items) { return f(items.length); } }",
        "class Main { private int f(int unused) { return 7; } int g(int a, int b) { return f(a / b); } }",
        "class Main { private int f(int unused) { return 7; } int g(int a) { return f(-a); } }",
        "class Main { private int f(boolean unused) { return 7; } int g(boolean x) { return f(!x); } }",
        r#"class Main { private int f(String unused) { return 7; } int g(String x) { return f("v=" + x); } }"#,
        "class Main { private int f(int unused) { return 7; } int g() { return f(1); } }",
        "class Main { private int f(int unused) { return 7; } int g(int n) { return f(n); } }",
        "class Main { private int f(int unused) { return 7; } int g(int n) { return f(n + 1); } }",
        "class Main { private int f(String unused) { return 7; } int g(String s) { return f(s); } }",
        "class Main { int value; private int f(int unused) { return 7; } int g() { return f(this.value); } }",
        "class Main { static int value; private int f(int unused) { return 7; } int g() { return f(value); } }",
        "class Main { private int f(int unused) { return 7; } int g(int n) { return f(n / 2); } }",
        "class Main { private int f(int unused) { return 7; } int g(boolean flag) { return f(flag ? 1 : 2); } }",
        "class Main { private int f(int unused) { return 7; } int g(long n) { return f((int) n); } }",
        "class Main { private int f(Object unused) { return 7; } int g() { return f(1); } }",
        "class Main { private int f(String unused) { return 7; } int g() { return f(null); } }",
        "class Main { volatile int value; private int f(int unused) { return 7; } int g() { return f(value); } }",
        "class Main { static class Other { static int value = 7; } private int f(int unused) { return 7; } int g() { return f(Other.value); } }",
        "class Main { enum Mode { A } private int f(Mode unused) { return 7; } int g() { return f(Mode.A); } }",
    ] {
        assert!(assist_on_selection(source, "unused", "remove_unused_parameter").is_some(), "{source}");
    }
}

#[test]
fn move_parameter_preserves_argument_side_effects_and_overloads() {
    for (source, first, second) in [
        ("class Main { private int f(int first, int second) { return first + second; } int g(int x) { return f(x++, x); } }", "first", "second"),
        ("class Main { private int f(int first, int second) { return first + second; } int g(int x) { return f(x, --x); } }", "first", "second"),
        ("class Main { private int f(int first, int second) { return first + second; } int g(int x) { return f(x = 2, x); } }", "first", "second"),
        ("class Main { int side() { return 1; } private int f(int first, int second) { return first + second; } int g() { return f(side(), side()); } }", "first", "second"),
        (r#"class Main { private String f(String first, String second) { return first + second; } String g(Object x, Object y) { return f("v=" + x, "v=" + y); } }"#, "first", "second"),
        ("class Main { private int f(int first, String second) { return 7; } private int f(Object... values) { return 8; } int g() { return f(1, \"x\") + f(\"x\", 1); } }", "first", "second"),
    ] {
        assert!(assist_on_selection(source, first, "move_parameter_right").is_none(), "{source}");
        assert!(assist_on_selection(source, second, "move_parameter_left").is_none(), "{source}");
    }
    for source in [
        "class Main { int value; private int f(int first, int second) { return first + second; } int g(int n, Main obj) { return f(1 / n, obj.value); } }",
        "class Main { private int f(int first, int second) { return first + second; } int g(Integer boxed, int n) { return f(boxed, 1 / n); } }",
        "class Main { private int f(int first, int second) { return first + second; } int g(int[] a, int n) { return f(a[0], 1 / n); } }",
        "class Main { int value; private int f(int first, int second) { return first - second; } int g(Main user, int[] items) { return f(user.value, items.length); } }",
        "class Main { private int f(int first, int second) { return first - second; } int g(int x, int y) { return f(-x, y / x); } }",
        "class Main { private int f(int first, int second) { return first - second; } int g(int n) { return f(n + 1, 3); } }",
        "class Main { private int f(int first, int second) { return first + second; } int g(int n) { return f(1 / n, 3); } }",
        "class Main { private int f(int first, int second) { return first + second; } int g(Integer boxed) { return f(boxed, 3); } }",
        "class Main { int a, b; private int f(int first, int second) { return first - second; } int g() { return f(this.a, this.b); } }",
        "class Main { private int f(int first, int second) { return first - second; } int g(int n) { return f(n / 2, n + 1); } }",
        "class Main { volatile int v; private int f(int first, int second) { return first + second; } int g(int x) { return f(v, x); } }",
    ] {
        assert!(assist_on_selection(source, "first", "move_parameter_right").is_some(), "{source}");
        assert!(assist_on_selection(source, "second", "move_parameter_left").is_some(), "{source}");
    }
}

#[test]
fn assist_invert_if() {
    let fx = fixture(
        "class Main {\n    int f(int a) {\n        i$0f (a == 0) {\n            return 1;\n        } else {\n            return 2;\n        }\n    }\n}\n",
    );
    let text = assist(&fx, "invert_if").unwrap();
    assert!(
        text.contains("if (a != 0) {\n            return 2;\n        } else {\n            return 1;\n        }"),
        "{text}"
    );
}

/// Relational comparisons cannot be complemented for floating-point values:
/// either operand may be NaN, even if the other operand is integral.
#[test]
fn assist_concat_to_text_block_preserves_octal_literal_boundaries() {
    for (source, needle, expected) in [
        (
            r#"class Main { String f(){return "\1" + "2\nX";} }"#,
            "\"\\1\"",
            r#"\0012"#,
        ),
        (
            r#"class Main { String f(){return "\4" + "7\nY";} }"#,
            "\"\\4\"",
            r#"\0047"#,
        ),
        (
            r#"class Main { String f(){return "\17" + "3\nZ";} }"#,
            "\"\\17\"",
            r#"\0173"#,
        ),
    ] {
        let text = assist_on_selection(source, needle, "concat_to_text_block").unwrap();
        assert!(text.contains(expected), "{text}");
    }
    let ordinary = r#"class Main { String f(){return "a\nb";} }"#;
    assert!(assist_on_selection(ordinary, "\"a\\nb\"", "concat_to_text_block").is_some());
    for (source, needle, escaped) in [
        (
            r#"class Main { String f(){return "a\u0020\nb";} }"#,
            "\"a\\u0020",
            r#"a\s"#,
        ),
        (
            r#"class Main { String f(){return "a\u0009\nb";} }"#,
            "\"a\\u0009",
            r#"a\t"#,
        ),
        (
            r#"class Main { String f(){return "a\uu000c\nb";} }"#,
            "\"a\\uu000c",
            r#"a\f"#,
        ),
        (
            r#"class Main { String f(){return "a\\u0020\nb";} }"#,
            "\"a\\\\u0020",
            r#"a\\u0020"#,
        ),
    ] {
        let text = assist_on_selection(source, needle, "concat_to_text_block").unwrap();
        assert!(text.contains(escaped), "{text}");
    }
    let unicode_backslash = r#"class Main { String f(){return "a\u005cn\nb";} }"#;
    assert!(assist_on_selection(unicode_backslash, "\"a\\u005c", "concat_to_text_block").is_none());
}

#[test]
fn assist_invert_if_preserves_nan_comparisons() {
    for (lhs, rhs, operator, expected) in [
        ("double", "double", "<", "!(a < b)"),
        ("float", "float", ">", "!(a > b)"),
        ("double", "int", "<=", "!(a <= b)"),
        ("long", "float", ">=", "!(a >= b)"),
        ("Double", "Float", "<", "!(a < b)"),
        ("Float", "int", ">", "!(a > b)"),
        ("Integer", "Double", ">=", "!(a >= b)"),
        ("MissingType", "int", "<", "!(a < b)"),
        ("int", "long", "<", "a >= b"),
        ("char", "short", ">", "a <= b"),
        ("Integer", "Long", "<=", "a > b"),
        ("Character", "int", "<=", "a > b"),
        ("Long", "int", ">=", "a < b"),
        ("double", "float", "==", "a != b"),
        ("double", "double", "!=", "a == b"),
    ] {
        let fx = fixture(&format!(
            "class Main {{ int f({lhs} a, {rhs} b) {{ i$0f (a {operator} b) {{ return 1; }} else {{ return 2; }} }} }}"
        ));
        let text = assist(&fx, "invert_if").unwrap();
        assert!(
            text.contains(&format!(
                "if ({expected}) {{ return 2; }} else {{ return 1; }}"
            )),
            "{lhs} {operator} {rhs}: {text}"
        );
    }
}

#[test]
fn shared_negation_preserves_nan_in_demorgan_and_simplification() {
    let fx = fixture(
        "class Main { boolean f(double x, int y, long a, int b) { return x < y &$0& a >= b; } }",
    );
    let text = assist(&fx, "demorgan").unwrap();
    assert!(text.contains("return !(!(x < y) || a < b);"), "{text}");
    let fx = fixture("class Main { boolean f(double x, int y) { return (x < y) == fal$0se; } }");
    let text = assist(&fx, "simplify").unwrap();
    assert!(text.contains("return !(x < y);"), "{text}");
    let fx = fixture("class Main { boolean f(Float x, double y) { i$0f (x >= y) return false; else return true; } }");
    let text = assist(&fx, "simplify").unwrap();
    assert!(text.contains("return !(x >= y);"), "{text}");
}

#[test]
fn code_lens_lists_only_declarations_outside_excluded_subtrees() {
    let fx = fixture(
        r#"
abstract class Outer {
    Outer() {}
    abstract void implement();
    Object field = new Object() { void hiddenFieldMethod() {} };
    Runnable lambda = () -> { class HiddenLambda { void hiddenLambdaMethod() {} } };
    { class HiddenInit { void hiddenInitMethod() {} } }
    static { class HiddenStatic { void hiddenStaticMethod() {} } }
    void body() {
        class HiddenLocal { void hiddenLocalMethod() {} }
        Object o = new Object() { void hiddenBodyMethod() {} };
    }
    class Member { void memberMethod() {} }
    interface Contract {
        void contractMethod();
        default void defaultMethod() { class HiddenDefault {} }
        static void staticMethod() {}
    }
}
"#,
    );
    let file = fx.file();
    let lenses = crate::code_lens::code_lenses(&fx.db, file.source);
    let text = file.source.text(&fx.db);
    let actual: Vec<_> = lenses
        .iter()
        .map(|lens| (&text[lens.range], lens.kind))
        .collect();
    use crate::CodeLensKind::{Implementations as I, References as R};
    assert_eq!(
        actual,
        [
            ("Outer", R),
            ("Outer", I),
            ("Outer", R),
            ("implement", R),
            ("implement", I),
            ("body", R),
            ("Member", R),
            ("memberMethod", R),
            ("Contract", R),
            ("Contract", I),
            ("contractMethod", R),
            ("contractMethod", I),
            ("defaultMethod", R),
            ("staticMethod", R),
        ]
    );
}

#[test]
fn code_lens_counts_references_and_implementations() {
    let fx = fixture(
        r#"
//- /Shape.java
interface Shape { double area(); }
//- /Circle.java
class Circle implements Shape { public double area() { return 1; } }
//- /Main.java
class Main { double f(Shape s) { return s.area() + s.area(); } }
"#,
    );
    let shape = fx.file_by_path("/Shape.java");
    let lenses = crate::code_lens::code_lenses(&fx.db, shape.source);
    // 接口：引用 + 实现；抽象方法：引用 + 实现
    assert_eq!(lenses.len(), 4, "{lenses:?}");

    let text: &str = shape.source.text(&fx.db);
    let count = |name: &str, kind| {
        let lens = lenses
            .iter()
            .find(|l| {
                l.kind == kind
                    && &text[usize::from(l.range.start())..usize::from(l.range.end())] == name
            })
            .unwrap();
        let position = FilePosition {
            file_id: shape.file_id,
            offset: lens.range.start(),
        };
        crate::code_lens::code_lens_count(
            &fx.db,
            crate::WindowScope::All,
            &Default::default(),
            position,
            kind,
        )
    };
    assert_eq!(count("area", crate::CodeLensKind::References), 2);
    assert_eq!(count("area", crate::CodeLensKind::Implementations), 1);
    assert_eq!(count("Shape", crate::CodeLensKind::Implementations), 1);
}

#[test]
fn assist_inline_method() {
    let fx = fixture(
        "class Main {\n    private int sq$0uare(int n) {\n        return n * n;\n    }\n\n    int f(int a) {\n        return square(a + 1) + square(2);\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(
        text.contains("return ((a + 1) * (a + 1)) + (2 * 2);"),
        "{text}"
    );
    assert!(!text.contains("square"), "{text}");

    // 可以被覆写的方法、实参有副作用的调用都不内联
    let fx = fixture("class Main {\n    int tw$0ice(int n) { return n + n; }\n    int f() { return twice(1); }\n}\n");
    assert!(assist(&fx, "inline_method").is_none());
    let fx = fixture(
        "class Main {\n    private int tw$0ice(int n) { return n + n; }\n    int g() { return 1; }\n    int f() { return twice(g()); }\n}\n",
    );
    assert!(assist(&fx, "inline_method").is_none());
}

#[test]
fn inline_method_preserves_eager_argument_evaluation() {
    // Explicit writes to the same field and synchronized methods must still
    // be rejected even when ordinary read arguments are allowed.
    for (source, name) in [
        ("class Main { static int count; private static int change(int x) { return count++ + x; } int g() { return change(count); } }", "change"),
        ("class Main { private synchronized int locked(int x) { return x + 1; } int g() { return locked(3); } }", "locked"),
    ] {
        assert!(assist_on_selection(source, name, "inline_method").is_none(), "{source}");
    }
    // A whole return or single-variable initializer can evaluate arguments
    // in separate statements. This keeps the original exception and order.
    for (source, name, expected) in [
        ("class Main { private static int remove(int x) { return 7; } int g(int n) { return remove(1 / n); } }", "remove", "int inlinedArg = 1 / n; return 7;"),
        ("class Main { private static int choose(boolean run, int x) { return run ? x : 7; } int g(int n) { return choose(false, 1 / n); } }", "choose", "boolean inlinedArg = false; int inlinedArg2 = 1 / n; return inlinedArg ? inlinedArg2 : 7;"),
        ("class Main { int value; private static int reorder(int a, int b) { return b + a; } int g(int n, Main obj) { return reorder(1 / n, obj.value); } }", "reorder", "int inlinedArg = 1 / n; int inlinedArg2 = obj.value; return inlinedArg2 + inlinedArg;"),
        ("class Main { private int skip(int x) { return 7; } int g(Integer boxed) { return skip(boxed); } }", "skip", "int inlinedArg = boxed; return 7;"),
        ("class Main { private int skip(int x) { return 7; } int g(String[] items) { return skip(items.length); } }", "skip", "int inlinedArg = items.length; return 7;"),
        ("class Main { static int count; private static int change(int x) { return count++ + x; } int g(int n) { return change(1 / n); } }", "change", "int inlinedArg = 1 / n; return count++ + inlinedArg;"),
        (r#"class Main { String name; private String choose(boolean ok, String s) { return ok ? s : ""; } String g(Main user) { return choose(false, user.name); } }"#, "choose", r#"boolean inlinedArg = false; String inlinedArg2 = user.name; return inlinedArg ? inlinedArg2 : "";"#),
        (r#"class Main { private String choose(boolean ok, String s) { return ok ? s : ""; } String g(String[] items) { String value = choose(false, items[0]); return value; } }"#, "choose", r#"boolean inlinedArg = false; String inlinedArg2 = items[0]; String value = inlinedArg ? inlinedArg2 : "";"#),
        ("class Main { private int skip(int x) { return 7; } int g(int inlinedArg, int n) { return skip(1 / n); } }", "skip", "int inlinedArg2 = 1 / n; return 7;"),
    ] {
        let text = assist_on_selection(source, name, "inline_method").expect(source);
        assert!(text.contains(expected), "{text}");
    }
    // Keep normal inline actions available, including nested expressions
    // with no safe place to insert a temporary, as on the original assist.
    for (source, name) in [
        ("class Main { private static int skip(int x) { return 7; } int g(int n) { return skip(n); } }", "skip"),
        ("class Main { private static int choose(boolean b, int x) { return b ? x : 7; } int g(int n) { return choose(false, n); } }", "choose"),
        ("class Main { private static int pass(int x) { return x + 1; } int g(int n) { return pass(1 / n); } }", "pass"),
        ("class Main { private static int swap(int a, int b) { return b + a; } int g(int x, int y) { return swap(x, y); } }", "swap"),
        ("class Main { static int other, value; private static int change(int x) { return other++ + x; } int g() { return change(value); } }", "change"),
        (r#"class Main { private String choose(boolean ok, String s) { return ok ? s : ""; } String g(boolean flag, String[] items) { return flag ? choose(false, items[0]) : ""; } }"#, "choose"),
    ] {
        assert!(assist_on_selection(source, name, "inline_method").is_some(), "{source}");
    }
}

#[test]
fn inline_method_qualifies_fields_shadowed_at_call_site() {
    let fx = fixture(
        "class InlineField {\n    static String name = \"field\";\n    private static String fet$0ch() { return name; }\n\n    public static void main(String[] args) {\n        String name = \"local\";\n        System.out.println(fetch());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(
        text.contains("System.out.println(InlineField.name);"),
        "{text}"
    );

    let fx = fixture(
        "class Main {\n    int count;\n    private int cur$0rent() { return count + 1; }\n\n    int f(int count) {\n        return current() * count;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return (this.count + 1) * count;"), "{text}");

    // 没有遮蔽时保持原样
    let fx = fixture(
        "class Main {\n    int count;\n    private int cur$0rent() { return count; }\n\n    int f(int other) {\n        return current() + other;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return count + other;"), "{text}");
}

#[test]
fn inline_method_casts_arguments_to_keep_overload() {
    let fx = fixture(
        "class InlineOverload {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static String wr$0ap(Object n) { return render(n); }\n\n    public static void main(String[] args) {\n        System.out.println(wrap(\"x\"));\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(
        text.contains("System.out.println(render((Object) \"x\"));"),
        "{text}"
    );

    // 基本类型拓宽之后再运算：不转换就会按 int 溢出
    let fx = fixture(
        "class Main {\n    private static long sq$0uare(long n) { return n * n; }\n\n    long f(int a) {\n        return square(a);\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return ((long) a) * ((long) a);"), "{text}");

    // 类型相同不加转换
    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    private static String wr$0ap(Object n) { return render(n); }\n\n    String f(Object o) {\n        return wrap(o);\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return render(o);"), "{text}");

    // 方法自己的类型形参在调用处写不出来：不提供
    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static <T> String wr$0ap(T n) { return render(n); }\n\n    String f() {\n        return wrap(\"x\");\n    }\n}\n",
    );
    assert!(assist(&fx, "inline_method").is_none());
}

#[test]
fn inline_method_casts_result_to_return_type() {
    // 方法体表达式的类型和返回类型不同：按返回类型转换，调用的值才按原来的类型参与重载和运算
    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static Object g$0et() { return \"x\"; }\n\n    String f() {\n        return render(get());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return render((Object) \"x\");"), "{text}");

    let fx = fixture(
        "class Main {\n    private static int co$0de() { return 'a'; }\n\n    void f() {\n        System.out.println(code());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("System.out.println((int) 'a');"), "{text}");

    let fx = fixture(
        "class Main {\n    private static int i$0d(int x) { return x; }\n\n    void f() {\n        System.out.println(id('a'));\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("System.out.println((int) 'a');"), "{text}");

    let fx = fixture(
        "class Main {\n    private static long b$0ig() { return 100000; }\n\n    long f() {\n        return big() * 100000;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return ((long) 100000) * 100000;"), "{text}");

    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static String n$0ame() { return \"x\"; }\n\n    String f() {\n        return render(name());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return render(\"x\");"), "{text}");
}

#[test]
fn move_class_updates_package_and_imports() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
    static String pad(String s) { return Helper.trim(s); }
}
//- /app/util/Helper.java
package app.util;

public class Helper {
    static String trim(String s) { return Strings.pad(s); }
}
//- /app/Main.java
package app;

import app.util.Strings;

class Main { String f() { return Strings.pad(""); } }
"#,
    );
    let moved = fx.file_by_path("/app/util/Strings.java");
    let change = crate::move_class::move_to_package(
        &fx.db,
        crate::WindowScope::All,
        moved.file_id,
        "app.text",
    );
    let files = apply_change(&fx, &change);
    let text_of = |path: &str| {
        &files
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("{path} 没有被修改"))
            .1
    };

    let strings = text_of("/app/util/Strings.java");
    assert!(strings.starts_with("package app.text;\n"), "{strings}");
    assert!(
        strings.contains("import app.util.Helper;"),
        "原包里的类需要 import: {strings}"
    );

    assert!(text_of("/app/Main.java").contains("import app.text.Strings;"));
    assert!(
        text_of("/app/util/Helper.java").contains("import app.text.Strings;"),
        "原来同包的使用者要补 import"
    );

    // 包没变就没有修改
    assert!(crate::move_class::move_to_package(
        &fx.db,
        crate::WindowScope::All,
        moved.file_id,
        "app.util"
    )
    .is_empty());
}

#[test]
fn moving_a_package_keeps_classes_moved_together_unimported() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
    static String pad(String s) { return Helper.trim(s) + Other.x(); }
}
//- /app/util/Helper.java
package app.util;

public class Helper {
    static String trim(String s) { return Strings.pad(s); }
}
//- /app/util/Other.java
package app.util;

public class Other {
    static String x() { return Strings.pad(""); }
}
//- /app/Main.java
package app;

import app.util.Strings;
import app.util.Helper;

class Main { String f() { return Strings.pad("") + Helper.trim(""); } }
"#,
    );
    // Strings 和 Helper 一起移到 app.text，Other 留在原包
    let moves = vec![
        (
            fx.file_by_path("/app/util/Strings.java").file_id,
            "app.text".to_owned(),
        ),
        (
            fx.file_by_path("/app/util/Helper.java").file_id,
            "app.text".to_owned(),
        ),
    ];
    let change = crate::move_class::move_files(&fx.db, crate::WindowScope::All, &moves);
    let files = apply_change(&fx, &change);
    let text_of = |path: &str| {
        &files
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("{path} 没有被修改"))
            .1
    };
    let strings = text_of("/app/util/Strings.java");
    assert!(strings.starts_with("package app.text;\n"), "{strings}");
    assert!(
        !strings.contains("import app.util.Helper;"),
        "一起移动的类不需要 import: {strings}"
    );
    assert!(!strings.contains("import app.text.Helper;"), "{strings}");
    assert!(
        strings.contains("import app.util.Other;"),
        "留在原包的类要 import: {strings}"
    );
    let helper = text_of("/app/util/Helper.java");
    assert!(!helper.contains("import app.text.Strings;"), "{helper}");
    assert!(text_of("/app/util/Other.java").contains("import app.text.Strings;"));
    let main = text_of("/app/Main.java");
    assert!(
        main.contains("import app.text.Strings;") && main.contains("import app.text.Helper;"),
        "{main}"
    );
}

#[test]
fn test_jar_dependency_exposes_test_classes_to_main_code() {
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let visible = |target: Option<DependencyTarget>| {
        let mut fx = fixture(
            r#"
//- /core/src/test/java/core/Fixtures.java
package core;
public class Fixtures {}
//- /app/src/main/java/app/Main.java
package app;
class Main {}
"#,
        );
        let ws = workspace(&fx.db);
        let mut files = (**ws.files(&fx.db)).clone();
        for (module, root, path) in [
            (
                0,
                SourceRootKind::Test,
                "/core/src/test/java/core/Fixtures.java",
            ),
            (1, SourceRootKind::Main, "/app/src/main/java/app/Main.java"),
        ] {
            let file = fx.file_by_path(path);
            files.insert(
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: FileKind::Workspace {
                        module: Some(ModuleId(module)),
                        root,
                    },
                },
            );
        }
        let module = |name: &str, dependencies| ModuleData {
            name: name.to_owned(),
            root: PathBuf::from(format!("/{name}")),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies,
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            rules: Default::default(),
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let project = ProjectGraph {
            modules: vec![
                module("core", Vec::new()),
                module(
                    "app",
                    target
                        .map(|target| Dependency {
                            target,
                            scope: Scope::Compile,
                        })
                        .into_iter()
                        .collect(),
                ),
            ],
            ..ProjectGraph::default()
        };
        ws.set_files(&mut fx.db).to(Arc::new(files));
        ws.set_project(&mut fx.db).to(Arc::new(project));
        let class = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "core/Fixtures")
            .unwrap();
        let main = fx.file_by_path("/app/src/main/java/app/Main.java").source;
        hir::is_visible_from(&fx.db, Some(main), class)
    };
    assert!(visible(Some(DependencyTarget::ModuleTests(ModuleId(0)))));
    assert!(!visible(Some(DependencyTarget::Module(ModuleId(0)))));
    assert!(!visible(None));
}

#[test]
fn test_sources_use_their_own_language_level() {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /core/src/main/java/core/Point.java
package core;
record Point(int x, int y) {}
//- /core/src/test/java/core/PointTest.java
package core;
record Pair(int a, int b) {}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (root, path) in [
        (SourceRootKind::Main, "/core/src/main/java/core/Point.java"),
        (
            SourceRootKind::Test,
            "/core/src/test/java/core/PointTest.java",
        ),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(0)),
                    root,
                },
            },
        );
    }
    let project = ProjectGraph {
        modules: vec![ModuleData {
            name: "core".to_owned(),
            root: PathBuf::from("/core"),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: Some(11),
            api_release: Some(17),
            test_language_level: Some(17),
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            rules: Default::default(),
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        }],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let errors = |path: &str| -> Vec<String> {
        let file = fx.file_by_path(path).source;
        ide_diagnostics::diagnostics(&fx.db, file, &ide_diagnostics::DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.severity == ide_diagnostics::Severity::Error)
            .map(|d| d.message)
            .collect()
    };
    let main = errors("/core/src/main/java/core/Point.java");
    assert!(
        main.iter().any(|m| m.contains("16")),
        "主代码按 11 检查: {main:?}"
    );
    let test = errors("/core/src/test/java/core/PointTest.java");
    assert!(test.is_empty(), "测试代码按 17 检查: {test:?}");
}

#[test]
fn anonymous_to_lambda_needs_java_8() {
    let source = r#"
class Main {
    void f() {
        Runnable r = new Run$0nable() {
            public void run() {
                System.out.println("x");
            }
        };
    }
}
"#;
    let fx = fixture_with_level(source, 7);
    assert_eq!(assist(&fx, "anonymous_to_lambda"), None);

    let fx = fixture_with_level(source, 8);
    let text = assist(&fx, "anonymous_to_lambda").expect("Java 8 可以改成 lambda");
    assert!(text.contains("Runnable r = () ->"), "{text}");
}

#[test]
fn anonymous_to_lambda_rejects_implicit_this() {
    for body in [
        // 匿名类自己（从 Object 继承来）的实例方法
        "System.out.println(getClass());",
        "System.out.println(hashCode());",
        // 函数式接口的默认方法
        "helper();",
    ] {
        let source = format!(
            "interface Task {{\n    void run();\n    default void helper() {{}}\n}}\nclass Main {{\n    static Task t = new Ta$0sk() {{\n        public void run() {{ {body} }}\n    }};\n}}\n"
        );
        let fx = fixture_with_level(&source, 8);
        assert_eq!(assist(&fx, "anonymous_to_lambda"), None, "{body}");
    }
    // 外层类的成员、静态方法：仍然可以
    let fx = fixture_with_level(
        "class Main {\n    int count;\n    static void log(Object o) {}\n    void f() {\n        Runnable r = new Run$0nable() {\n            public void run() { log(count); }\n        };\n    }\n}\n",
        8,
    );
    let text = assist(&fx, "anonymous_to_lambda").unwrap();
    assert!(text.contains("Runnable r = () -> log(count);"), "{text}");
}

#[test]
fn method_ref_to_lambda_accepts_simple_bound_receivers() {
    for (expression, expected) in [
        ("field::g$0et", "() -> field.get()"),
        ("this.field::g$0et", "() -> this.field.get()"),
        ("nullable::g$0et", "() -> nullable.get()"),
        ("nullable.field::g$0et", "() -> nullable.field.get()"),
        ("(nullable)::g$0et", "() -> (nullable).get()"),
        ("array[i]::g$0et", "() -> array[i].get()"),
        ("this::g$0et", "() -> this.get()"),
        ("super::g$0et", "() -> super.get()"),
    ] {
        let source = format!(
            r#"
interface F {{ int run(); }}
class Base {{ int get() {{ return 1; }} }}
class C extends Base {{
    C field;
    F f(C nullable, C[] array, int i) {{ return {expression}; }}
}}
"#
        );
        let text = assist(&fixture(&source), "method_ref_to_lambda")
            .unwrap_or_else(|| panic!("missing assist for {expression}"));
        assert!(text.contains(expected), "{expression}: {text}");
    }

    for declaration in [
        "final C stable = new C();",
        "C stable = new C();",
        "C stable = make();",
        "final C stable; stable = make();",
    ] {
        let source = format!(
            r#"
interface F {{ int run(); }}
class C {{
    int get() {{ return 1; }}
    C make() {{ return new C(); }}
    F f() {{ {declaration} return stable::g$0et; }}
}}
"#
        );
        let text = assist(&fixture(&source), "method_ref_to_lambda")
            .unwrap_or_else(|| panic!("missing assist for {declaration}"));
        assert!(text.contains("() -> stable.get()"), "{text}");
    }
}

#[test]
fn method_ref_to_lambda_rejects_effectful_receivers_and_mutable_local_captures() {
    for expression in [
        "make()::g$0et",
        "make().field::g$0et",
        "new C()::g$0et",
        "new C().field::g$0et",
        "(nullable = field)::g$0et",
        "array[i++]::g$0et",
        "array[nextIndex()]::g$0et",
    ] {
        let source = format!(
            r#"
interface F {{ int run(); }}
class C {{
    static C make() {{ return new C(); }}
    static int nextIndex() {{ return 0; }}
    C field;
    int get() {{ return 1; }}
    F f(C nullable, C[] array, int i) {{ return {expression}; }}
}}
"#
        );
        assert!(
            assist(&fixture(&source), "method_ref_to_lambda").is_none(),
            "{expression}"
        );
    }
    for source in [
        r#"
interface F { int run(); }
class C {
    int get() { return 1; }
    F f() { C stable = new C(); F result = stable::g$0et; stable = new C(); return result; }
}
"#,
        r#"
interface F { int run(); }
class C {
    C field;
    int get() { return 1; }
    F f(C stable) { F result = stable.field::g$0et; stable = new C(); return result; }
}
"#,
        r#"
interface F { int run(); }
class C {
    int get() { return 1; }
    F f(C stable) { F result = stable::g$0et; (stable) = new C(); return result; }
}
"#,
        r#"
interface F { int run(); }
class C {
    int get() { return 1; }
    F f(C[] array, int i) { F result = array[i]::g$0et; i++; return result; }
}
"#,
    ] {
        assert!(
            assist(&fixture(source), "method_ref_to_lambda").is_none(),
            "{source}"
        );
    }
}

#[test]
fn method_ref_to_lambda_avoids_parameter_name_collisions() {
    let source = r#"
interface F { int run(int i); }
class C {
    static int twice(int n) { return n * 2; }
    F f(int i) { return C::tw$0ice; }
}
"#;
    let text = assist(&fixture(source), "method_ref_to_lambda").unwrap();
    assert!(text.contains("i2 -> C.twice(i2)"), "{text}");
    let source = r#"
interface F { int run(C c); }
class C {
    int get() { return 1; }
    F f(C c) { return C::g$0et; }
}
"#;
    let text = assist(&fixture(source), "method_ref_to_lambda").unwrap();
    assert!(text.contains("c2 -> c2.get()"), "{text}");
}

#[test]
fn method_ref_to_lambda_avoids_java_keywords() {
    let source = r#"
interface F { int run(Class c); }
class Class { int read() { return 6; } }
class Main { F f() { return Class::re$0ad; } }
"#;
    let text = assist(&fixture(source), "method_ref_to_lambda").unwrap();
    assert!(text.contains("arg -> arg.read()"), "{text}");
}

#[test]
fn method_ref_to_lambda_keeps_array_dimensions() {
    let source =
        "interface F { String[][] make(int n); }\nclass Main { F f = String[][]::n$0ew; }\n";
    let fx = fixture(source);
    let text = assist(&fx, "method_ref_to_lambda").unwrap();
    assert!(text.contains("F f = i -> new String[i][];"), "{text}");
}

#[test]
fn switch_to_arrow_needs_java_14() {
    let source = r#"
class Main {
    void f(int n) {
        sw$0itch (n) {
            case 1:
                System.out.println("one");
                break;
            default:
                System.out.println("other");
        }
    }
}
"#;
    let fx = fixture_with_level(source, 11);
    assert_eq!(assist(&fx, "switch_to_arrow"), None);

    let fx = fixture_with_level(source, 17);
    let text = assist(&fx, "switch_to_arrow").expect("Java 14 起可以改成 `->`");
    assert!(
        text.contains("case 1 -> System.out.println(\"one\");"),
        "{text}"
    );
}

#[test]
fn fix_all_applies_behavior_preserving_fixes_only() {
    let fx = fixture(
        r#"
//- /app/Main.java
package app;

class Main {
    void f(String s, int[] a) {
        int b[] = a;
        String t = s.toString();
        String u = new String("x");
        boolean same = u == "x";
        String v = new String(s);
        String q = "p=" + s.toString();
        String obj = "p=" + new Object().toString();
        String dynamic = new Object().toString() + s;
        String fold = "x".toString() + "y";
        String r = new String("fixed").toString();
        int nullable = new String(s).length();
        int safeLength = new String("x").length();
        int size = new String(s + t).length();
        int literalLength = "text".toString().length();
        new RuntimeException("x");
        System.out.println(b.length + t);
    }
}
"#,
    );
    let file_id = fx.files[0].file_id;
    let fix = crate::assists::fix_all(&fx.db, file_id).expect("应当有可修的问题");
    assert_eq!(fix.kind, crate::AssistKind::FixAll);
    let text = apply_change(&fx, &fix.change).remove(0).1;
    assert!(text.contains("int[] b = a;"), "{text}");
    for retained in [
        "String t = s.toString();",
        "String u = new String(\"x\");",
        "String v = new String(s);",
        "String q = \"p=\" + s.toString();",
        "String obj = \"p=\" + new Object();",
        "String dynamic = new Object().toString() + s;",
        "String fold = \"x\".toString() + \"y\";",
        "String r = new String(\"fixed\");",
        "int nullable = new String(s).length();",
        "int safeLength = \"x\".length();",
        "int size = (s + t).length();",
        "int literalLength = \"text\".length();",
    ] {
        assert!(text.contains(retained), "missing {retained} in {text}");
    }
    // 会改变行为的修复（补上 throw）不在其中
    assert!(
        text.contains("        new RuntimeException(\"x\");"),
        "{text}"
    );
}

#[test]
fn fix_all_preserves_boxing_receiver_effects_and_valid_unboxing_syntax() {
    let fx = fixture(
        r#"
class Main {
    static Integer receiver() { throw new RuntimeException(); }
    void f(Integer n, int x) {
        Integer a = receiver().valueOf(x);
        Integer b = Integer.valueOf(x);
        int c = n . intValue();
        System.out.println(a + b + c);
    }
}
"#,
    );
    let fix = crate::assists::fix_all(&fx.db, fx.file().file_id).expect("safe boxing edits");
    let text = apply_change(&fx, &fix.change).remove(0).1;
    assert!(
        text.contains("Integer a = receiver().valueOf(x);"),
        "{text}"
    );
    assert!(text.contains("Integer b = x;"), "{text}");
    assert!(text.contains("int c = n ;"), "{text}");
}

#[test]
fn same_name_classes_in_different_modules_are_distinct() {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /alpha/src/main/java/com/acme/Config.java
package com.acme;
public class Config { public int alphaPort; public static class Inner {} }
//- /alpha/src/main/java/com/acme/App.java
package com.acme;
class App {}
//- /beta/src/main/java/com/acme/Config.java
package com.acme;
public class Config { public String betaHost; public static class Inner {} }
//- /beta/src/main/java/com/acme/App.java
package com.acme;
class App {}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (module, path) in [
        (0, "/alpha/src/main/java/com/acme/Config.java"),
        (0, "/alpha/src/main/java/com/acme/App.java"),
        (1, "/beta/src/main/java/com/acme/Config.java"),
        (1, "/beta/src/main/java/com/acme/App.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |name: &str| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        compilations: Default::default(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: Vec::new(),
        output_dirs: Vec::new(),
        encoding: None,
        replaced_jars: Vec::new(),
        repackaged_jars: Vec::new(),
        spring_active_profiles: None,
        rules: Default::default(),
        artifact: None,
        transitive_dependencies: false,
        source_sets: Vec::new(),
    };
    let project = ProjectGraph {
        modules: vec![module("alpha"), module("beta")],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let db = &fx.db;
    let file = |path: &str| fx.file_by_path(path).source;
    let resolve = |path: &str| hir::lookup_class_from(db, Some(file(path)), "com/acme/Config");
    let alpha = resolve("/alpha/src/main/java/com/acme/App.java").unwrap();
    let beta = resolve("/beta/src/main/java/com/acme/App.java").unwrap();
    assert_ne!(alpha, beta);
    assert_eq!(alpha.binary_name(db), beta.binary_name(db));
    assert_eq!(
        hir::class_copies(db, hir::Platform::of_workspace(db), "com/acme/Config").len(),
        2
    );
    let fields = |class| {
        hir::class_data(db, class)
            .unwrap()
            .fields
            .iter()
            .map(|f| f.name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(fields(alpha), ["alphaPort"]);
    assert_eq!(fields(beta), ["betaHost"]);
    // 成员类型和外层类跟着所在的那一份走
    let inner = hir::nested_class(db, beta, "Inner").unwrap();
    assert_eq!(hir::outer_class(db, inner), Some(beta));
    assert_ne!(Some(inner), hir::nested_class(db, alpha, "Inner"));
    // 协议数据里的类标识能还原成同一份
    assert_eq!(
        hir::class_by_key(db, hir::Platform::of_workspace(db), &beta.key(db)),
        Some(beta)
    );
    assert_eq!(
        hir::class_by_key(db, hir::Platform::of_workspace(db), &alpha.key(db)),
        Some(alpha)
    );
    // 声明节点对应的类是所在文件里的那一份
    let beta_file = file("/beta/src/main/java/com/acme/Config.java");
    assert_eq!(hir::class_in_file(db, beta_file, "com/acme/Config"), beta);
    // 不看上下文的全局查找取主副本
    assert_eq!(
        hir::lookup_class(db, hir::Platform::of_workspace(db), "com/acme/Config"),
        Some(alpha)
    );
}

#[test]
fn copies_of_a_class_are_compatible_across_modules() {
    // `jakarta.servlet.http.HttpServletRequest` 既在 `jakarta.servlet-api` 里，又在
    // `tomcat-embed-core` 里：别的模块的签名里用的是另一份，javac 只按名字认类
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /tomcat/src/main/java/web/Request.java
package web;
public interface Request { String uri(); }
//- /tomcat/src/main/java/web/Failure.java
package web;
public class Failure extends Exception {}
//- /tomcat/src/main/java/web/Rule.java
package web;
public class Rule { private static void run(Rule rule) {} }
//- /patched/src/main/java/web/Rule.java
package web;
public class Rule {
    private static void run(Rule rule) {}
    // the members are those of this copy, the parameter is the other one
    interface Config { Object HANDLER = spring.Holder.on(Rule::run); }
}
//- /spring/src/main/java/spring/Holder.java
package spring;
import web.Request;
public class Holder {
    public static Object on(java.util.function.Consumer<web.Rule> handler) { return null; }
    public static Request current() { return null; }
    public static void handle(Request request) {}
    public void init() throws web.Failure {}
    public static boolean hold(Box<Request> box) { return true; }
    public static Box<Request> box() { return null; }
}
//- /spring/src/main/java/spring/Box.java
package spring;
public class Box<T> {}
//- /api/src/main/java/web/Request.java
package web;
public interface Request { String uri(); }
//- /api/src/main/java/web/Failure.java
package web;
public class Failure extends Exception {}
//- /app/src/main/java/app/Main.java
package app;
import web.Failure;
import web.Request;
class Main extends spring.Holder {
    Request get() { return spring.Holder.current(); }
    void pass(Request request) { spring.Holder.handle(request); }
    @Override
    public void init() throws Failure { super.init(); }
    // 类型实参里的副本也是同一个类型
    boolean holdIt(spring.Box<Request> box) { return spring.Holder.hold(box); }
    spring.Box<Request> boxIt() { return spring.Holder.box(); }
}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (module, path) in [
        (0, "/tomcat/src/main/java/web/Request.java"),
        (0, "/tomcat/src/main/java/web/Failure.java"),
        (1, "/spring/src/main/java/spring/Holder.java"),
        (1, "/spring/src/main/java/spring/Box.java"),
        (2, "/api/src/main/java/web/Request.java"),
        (2, "/api/src/main/java/web/Failure.java"),
        (3, "/app/src/main/java/app/Main.java"),
        (0, "/tomcat/src/main/java/web/Rule.java"),
        (4, "/patched/src/main/java/web/Rule.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |name: &str, deps: &[u32]| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        compilations: Default::default(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: deps
            .iter()
            .map(|&m| Dependency {
                target: DependencyTarget::Module(ModuleId(m)),
                scope: Scope::Compile,
            })
            .collect(),
        output_dirs: Vec::new(),
        encoding: None,
        replaced_jars: Vec::new(),
        repackaged_jars: Vec::new(),
        spring_active_profiles: None,
        rules: Default::default(),
        artifact: None,
        transitive_dependencies: false,
        source_sets: Vec::new(),
    };
    let project = ProjectGraph {
        modules: vec![
            module("tomcat", &[]),
            module("spring", &[0]),
            module("api", &[]),
            // app 看到的是 api 里的那一份，spring 的签名里是 tomcat 里的那一份
            module("app", &[2, 1]),
            module("patched", &[1]),
        ],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let errors: Vec<String> = [
        "/app/src/main/java/app/Main.java",
        "/patched/src/main/java/web/Rule.java",
    ]
    .into_iter()
    .flat_map(|path| {
        ide_diagnostics::diagnostics(
            &fx.db,
            fx.file_by_path(path).source,
            &ide_diagnostics::DiagnosticsConfig::default(),
        )
    })
    .filter(|d| d.severity == ide_diagnostics::Severity::Error)
    .map(|d| d.message)
    .collect();
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn two_versions_of_an_interface_do_not_conflict_with_each_other() {
    // old 和 new 是同一个库的两个版本：ext 的签名里用的是 old 那一份，app 自己写的是 new 那一份
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /old/src/main/java/lib/Base.java
package lib;
public interface Base<T> {
    default T one(T t) { return t; }
    default int two() { return 2; }
    default <R> R three(T t, R r) { return r; }
}
//- /new/src/main/java/lib/Base.java
package lib;
public interface Base<U> {
    default U one(U t) { return t; }
    default int two() { return 2; }
    default <Q> Q three(U t, Q r) { return r; }
    default int four() { return 4; }
}
//- /old/src/main/java/lib/Top.java
package lib;
public interface Top { default int run() { return 1; } }
//- /new/src/main/java/lib/Top.java
package lib;
public interface Top { default int run() { return 1; } }
//- /old/src/main/java/lib/Sub.java
package lib;
public interface Sub extends Top {}
//- /new/src/main/java/lib/Sub.java
package lib;
public interface Sub {}
//- /old/src/main/java/lib/Task.java
package lib;
public interface Task { void go(); }
//- /new/src/main/java/lib/Task.java
package lib;
public interface Task { void go(); }
//- /old/src/main/java/lib/Job.java
package lib;
public interface Job extends Task { default void go() {} }
//- /new/src/main/java/lib/Job.java
package lib;
public interface Job { default void go() {} }
//- /old/src/main/java/lib/Box.java
package lib;
public interface Box<T> { default void open() {} }
//- /new/src/main/java/lib/Box.java
package lib;
public interface Box<T> { default void open() {} }
//- /old/src/main/java/lib/Pair.java
package lib;
public interface Pair<T> {
    default void put(T t, String s) {}
    default void put(T t, Integer i) {}
}
//- /new/src/main/java/lib/Pair.java
package lib;
public interface Pair<T> {
    default void put(T t, Integer i) {}
    default void put(T t, String s) {}
}
//- /old/src/main/java/lib/Alias.java
package lib;
public interface Alias<T> { default void f(T t) {} default void f(String s) {} }
//- /new/src/main/java/lib/Alias.java
package lib;
public interface Alias<T> { default void f(T t) {} default void f(String s) {} }
//- /old/src/main/java/lib/Deep.java
package lib;
public interface Deep<T extends CharSequence, U extends java.io.Serializable> {
    default void f(T[][][][][][][][][][][][][][][][] t) {}
    default void f(U[][][][][][][][][][][][][][][][] u) {}
}
//- /new/src/main/java/lib/Deep.java
package lib;
public interface Deep<T extends CharSequence, U extends java.io.Serializable> {
    default void f(T[][][][][][][][][][][][][][][][] t) {}
    default void f(U[][][][][][][][][][][][][][][][] u) {}
}
//- /ext/src/main/java/ext/ExtDeep.java
package ext;
public interface ExtDeep<T extends CharSequence, U extends java.io.Serializable> extends lib.Deep<T, U> {}
//- /ext/src/main/java/ext/ExtPair.java
package ext;
public interface ExtPair<T> extends lib.Pair<T> {}
//- /ext/src/main/java/ext/ExtAlias.java
package ext;
public interface ExtAlias<T> extends lib.Alias<T> {}
//- /ext/src/main/java/ext/OwnAlias.java
package ext;
public interface OwnAlias<T> extends lib.Alias<T> { default void f(T t) {} }
//- /ext/src/main/java/ext/ExtBase.java
package ext;
public interface ExtBase<T> extends lib.Base<T> {
    default int two() { return 4; }
    default int extra() { return 5; }
}
//- /ext/src/main/java/ext/ExtSub.java
package ext;
public interface ExtSub extends lib.Sub { default int run() { return 2; } }
//- /ext/src/main/java/ext/ExtJob.java
package ext;
public interface ExtJob extends lib.Job {}
//- /ext/src/main/java/ext/TextBox.java
package ext;
public interface TextBox extends lib.Box<String> {}
//- /ext/src/main/java/ext/NumberBox.java
package ext;
public interface NumberBox extends lib.Box<Integer> {}
//- /app/src/main/java/app/Valid.java
package app;
import ext.*;
import lib.*;
interface Overloads extends Pair<Long>, ExtPair<Long> {}
interface Mapper extends Base<String>, ExtBase<String> {}
class Both implements ExtBase<String>, Base<String> {}
enum Kind implements Base<String>, ExtBase<String> { A }
interface Own extends Base<String> { default String one(String s) { return s; } }
class Overridden implements Own, ExtBase<String> {}
class Nested {
    void f() {
        class Local implements Base<String>, ExtBase<String> {}
        new Mapper() {};
    }
}
//- /app/src/main/java/app/Invalid.java
package app;
import ext.*;
import lib.*;
interface Other { default int extra() { return 1; } }
interface Unrelated extends Other, Base<String>, ExtBase<String> {}
interface Same { default String one(String s) { return s; } }
interface SameSignature extends Same, Base<String>, ExtBase<String> {}
// 新版的 Sub 不再继承 Top，新版的 Job 不再继承 Task
class NoLongerOverridden implements ExtSub, Top {}
interface NoLongerATask extends Job, ExtJob, Task {}
// 同一个泛型接口不能以不同的类型实参继承
interface MixedArguments extends Box<String>, TextBox, NumberBox {}
// f(T) 和 f(String) 是同一个类型里的两个方法
interface TwoMethods extends Alias<String>, ExtAlias<String> {}
class OneOverridden implements OwnAlias<String>, Alias<String> {}
interface OneCopy extends Deep<String, String> {}
interface TwoCopies extends Deep<String, String>, ExtDeep<String, String> {}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    let names = ["old", "ext", "new", "app"];
    for (module, path) in [
        (0, "/old/src/main/java/lib/Base.java"),
        (2, "/new/src/main/java/lib/Base.java"),
        (0, "/old/src/main/java/lib/Top.java"),
        (2, "/new/src/main/java/lib/Top.java"),
        (0, "/old/src/main/java/lib/Sub.java"),
        (2, "/new/src/main/java/lib/Sub.java"),
        (0, "/old/src/main/java/lib/Task.java"),
        (2, "/new/src/main/java/lib/Task.java"),
        (0, "/old/src/main/java/lib/Job.java"),
        (2, "/new/src/main/java/lib/Job.java"),
        (0, "/old/src/main/java/lib/Pair.java"),
        (2, "/new/src/main/java/lib/Pair.java"),
        (0, "/old/src/main/java/lib/Alias.java"),
        (2, "/new/src/main/java/lib/Alias.java"),
        (0, "/old/src/main/java/lib/Deep.java"),
        (2, "/new/src/main/java/lib/Deep.java"),
        (1, "/ext/src/main/java/ext/ExtDeep.java"),
        (1, "/ext/src/main/java/ext/ExtPair.java"),
        (1, "/ext/src/main/java/ext/ExtAlias.java"),
        (1, "/ext/src/main/java/ext/OwnAlias.java"),
        (0, "/old/src/main/java/lib/Box.java"),
        (2, "/new/src/main/java/lib/Box.java"),
        (1, "/ext/src/main/java/ext/ExtBase.java"),
        (1, "/ext/src/main/java/ext/ExtSub.java"),
        (1, "/ext/src/main/java/ext/ExtJob.java"),
        (1, "/ext/src/main/java/ext/TextBox.java"),
        (1, "/ext/src/main/java/ext/NumberBox.java"),
        (3, "/app/src/main/java/app/Valid.java"),
        (3, "/app/src/main/java/app/Invalid.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |idx: usize, deps: &[u32]| ModuleData {
        name: names[idx].to_owned(),
        root: PathBuf::from(format!("/{}", names[idx])),
        source_roots: Vec::new(),
        compilations: Default::default(),
        api_release: None,
        language_level: None,
        preview: false,
        test_language_level: None,
        dependencies: deps
            .iter()
            .map(|&m| Dependency {
                target: DependencyTarget::Module(ModuleId(m)),
                scope: Scope::Compile,
            })
            .collect(),
        output_dirs: Vec::new(),
        encoding: None,
        replaced_jars: Vec::new(),
        repackaged_jars: Vec::new(),
        spring_active_profiles: None,
        rules: Default::default(),
        artifact: None,
        transitive_dependencies: false,
        source_sets: Vec::new(),
    };
    let project = ProjectGraph {
        modules: vec![
            module(0, &[]),
            module(1, &[0]),
            module(2, &[]),
            module(3, &[2, 1]),
        ],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let errors = |path: &str| -> Vec<(String, String)> {
        let file = fx.file_by_path(path);
        ide_diagnostics::diagnostics(
            &fx.db,
            file.source,
            &ide_diagnostics::DiagnosticsConfig::default(),
        )
        .into_iter()
        .filter(|d| d.severity == ide_diagnostics::Severity::Error)
        .map(|d| {
            (
                d.code.as_str().to_owned(),
                slice(&fx, &NavFile::Source(file.file_id), d.range).to_owned(),
            )
        })
        .collect()
    };
    let valid = errors("/app/src/main/java/app/Valid.java");
    assert!(valid.is_empty(), "{valid:#?}");
    // 真正的冲突照报
    assert_eq!(
        errors("/app/src/main/java/app/Invalid.java"),
        [
            "Unrelated",
            "SameSignature",
            "NoLongerOverridden",
            "NoLongerATask",
            "MixedArguments",
            "TwoMethods",
            "OneOverridden",
            "OneCopy",
            "TwoCopies"
        ]
        .map(|name| ("incompatible-defaults".to_owned(), name.to_owned()))
    );
}

fn goto_in_annotation(marker: &str) -> (String, SymbolKind) {
    let fx = fixture(&format!(
        r#"
//- /m/MediaType.java
package m;
public class MediaType {{
    public static final String TEXT_PLAIN = "text/plain";
    public static class Nested {{ public static final int N = 1; }}
}}
//- /m/Mode.java
package m;
public enum Mode {{ FAST, SLOW }}
//- /m/Produces.java
package m;
public @interface Produces {{ String[] value() default "*/*"; Mode mode() default Mode.FAST; int n() default 0; }}
//- /b/Main.java
package b;
import m.MediaType;
import m.Mode;
import m.Produces;
import static m.MediaType.TEXT_PLAIN;
{marker}
"#
    ));
    let result = navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx))
        .expect("没有跳转目标");
    let nav = &result.info[0];
    (slice(&fx, &nav.file, nav.focus_range).to_string(), nav.kind)
}

#[test]
fn goto_definition_in_annotation_values() {
    let cases = [
        (
            "class Main { @Produces(MediaType.TEXT_PL$0AIN) String hello() { return \"\"; } }",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "class Main { @Produces(Media$0Type.TEXT_PLAIN) String hello() { return \"\"; } }",
            "MediaType",
            SymbolKind::Class,
        ),
        (
            "@Produces(m.MediaType.TEXT_PL$0AIN) class Main {}",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "@Produces(TEXT_PL$0AIN) class Main {}",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "@Produces(value = {MediaType.TEXT_PL$0AIN}, mode = Mode.SLOW) class Main {}",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "@Produces(mode = Mode.SL$0OW) class Main {}",
            "SLOW",
            SymbolKind::EnumConstant,
        ),
        (
            "@Produces(n = MediaType.Nested.$0N) class Main {}",
            "N",
            SymbolKind::Field,
        ),
        (
            "class Main { static final String LOCAL = \"x\"; @Produces(LOC$0AL) void f() {} }",
            "LOCAL",
            SymbolKind::Field,
        ),
    ];
    for (source, name, kind) in cases {
        assert_eq!(
            goto_in_annotation(source),
            (name.to_string(), kind),
            "{source}"
        );
    }
}

#[test]
fn goto_definition_in_lombok_onx_annotation_arg() {
    let cases = [
        (
            "@RequiredArgsConstructor(onConstru$0ctor_ = @Lazy) class Main {}",
            "onConstructor",
        ),
        (
            "class Main { @Getter(onMeth$0od_ = @Lazy) int x; }",
            "onMethod",
        ),
        (
            "class Main { @Setter(onPar$0am_ = @Lazy) int x; }",
            "onParam",
        ),
    ];
    for (usage, expected) in cases {
        let fx = fixture(&format!(
            r#"
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {{
    AnyAnnotation[] onConstructor() default {{}};
    @interface AnyAnnotation {{}}
}}
//- /lombok/Getter.java
package lombok;
public @interface Getter {{
    AnyAnnotation[] onMethod() default {{}};
    @interface AnyAnnotation {{}}
}}
//- /lombok/Setter.java
package lombok;
public @interface Setter {{
    AnyAnnotation[] onMethod() default {{}};
    AnyAnnotation[] onParam() default {{}};
    @interface AnyAnnotation {{}}
}}
//- /app/Lazy.java
package app;
public @interface Lazy {{}}
//- /app/Main.java
package app;
import lombok.*;
{usage}
"#
        ));
        let result = navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx))
            .expect("没有跳转目标");
        let nav = &result.info[0];
        assert_eq!(slice(&fx, &nav.file, nav.focus_range), expected, "{usage}");
        assert_eq!(nav.kind, SymbolKind::Method, "{usage}");
    }
}

/// `@FieldNameConstants.Include` 的静态字段也生成 `Fields` 常量，常量解析回字段声明。
#[test]
fn goto_definition_of_lombok_field_name_constants() {
    let fx = fixture(
        r#"
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants {
    boolean onlyExplicitlyIncluded() default false;
    @interface Include {}
    @interface Exclude {}
}
//- /app/Config.java
package app;
import lombok.experimental.FieldNameConstants;
@FieldNameConstants
public class Config {
    @FieldNameConstants.Include
    static String staticKey;
    @FieldNameConstants.Include
    String instance;
}
//- /app/Main.java
package app;
class Main {
    String run() {
        return Config.Fields.staticK$0ey + Config.Fields.instance;
    }
}
"#,
    );
    let result = navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx))
        .expect("没有跳转目标");
    let nav = &result.info[0];
    assert_eq!(nav.kind, SymbolKind::Field);
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "staticKey");
}

/// 光标处调用跳到的方法 / 构造器声明的开头。
fn constructor_target(text: &str) -> String {
    let fx = fixture(text);
    let result =
        navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    let nav = &result.info[0];
    let full = slice(&fx, &nav.file, nav.full_range);
    full.split(')').next().unwrap().to_owned() + ")"
}

#[test]
fn scoring_single_and_multiple_applicable_candidates() {
    for (args, expected) in [
        ("1", "static void choose(int n)"),
        ("", "static void choose(String... words)"),
        ("\"a\", \"b\"", "static void choose(String... words)"),
        ("\"a\"", "static void choose(Object x)"),
    ] {
        let text = format!(
            r#"
class Main {{
    static void choose(String... words) {{}}
    static void choose(Object x) {{}}
    static void choose(int n) {{}}
    void use() {{ cho$0ose({args}); }}
}}
"#
        );
        assert_eq!(constructor_target(&text), expected);
    }
}

/// lambda 体的形状、方法引用的形参个数排除不潜在适用的重载（JLS 15.12.2.1），和声明顺序无关。
#[test]
fn functional_arg_shape_picks_the_overload() {
    let src = r#"
interface Runnable { void run(); }
interface Callable<V> { V call() throws Exception; }
class Main {
    static String r(Runnable r) { return "r"; }
    static int r(Callable<String> c) { return 2; }
    void f() { r$0(() -> "x"); r(() -> {}); }
}
"#;
    assert_eq!(constructor_target(src), "static int r(Callable<String> c)");
    let void_body = src
        .replace("r$0(", "r(")
        .replace("r(() -> {})", "r$0(() -> {})");
    assert_eq!(
        constructor_target(&void_body),
        "static String r(Runnable r)"
    );

    // 方法引用：`helper` 只有一个形参，只匹配 `Function`
    let method_ref = r#"
interface Function<T, R> { R apply(T t); }
interface BiFunction<T, U, R> { R apply(T t, U u); }
class Main {
    static int helper(String s) { return 0; }
    static String a(BiFunction<String, String, Integer> p) { return ""; }
    static String a(Function<String, Integer> p) { return ""; }
    void f() { a$0(Main::helper); }
}
"#;
    assert_eq!(
        constructor_target(method_ref),
        "static String a(Function<String, Integer> p)"
    );
}

/// 多重 catch 的形参的类型是各备选的最小上界，不是第一个备选。
#[test]
fn multi_catch_parameter_picks_the_lub_overload() {
    let src = r#"
class Base extends Exception {}
class A extends Base {}
class B extends Base {}
class Main {
    static String f(A e) { return "a"; }
    static int f(Base e) { return 1; }
    static void g() throws A, B {}
    void use() {
        try { g(); } catch (A | B e) { f$0(e); }
    }
}
"#;
    assert_eq!(constructor_target(src), "static int f(Base e)");
}

/// 最小上界是交集（`Exception & Marker`、`Base & Marker`）时照旧按第一个备选解析重载和成员。
#[test]
fn multi_catch_parameter_with_intersection_lub_keeps_first_alternative() {
    let overload = r#"
class Main {
    interface Marker {}
    static class A extends Exception implements Marker {}
    static class B extends Exception implements Marker {}
    static String f(Object e) { return "wrong"; }
    static int f(Marker e) { return 1; }
    int use(boolean flag) {
        try { if (flag) throw new A(); else throw new B(); }
        catch (A | B e) { return f$0(e); }
    }
}
"#;
    assert_eq!(constructor_target(overload), "static int f(Marker e)");
    let members = r#"
class Main {
    interface Marker { int code(); }
    static class Base extends Exception { public int shared() { return 1; } }
    static class A extends Base implements Marker { public int code() { return 1; } }
    static class B extends Base implements Marker { public int code() { return 2; } }
    int use(boolean flag) {
        try { if (flag) throw new A(); else throw new B(); }
        catch (A | B e) { return e.shared$0() + e.code(); }
    }
}
"#;
    assert_eq!(constructor_target(members), "public int shared()");
    let generic = r#"
class Main {
    interface Marker<T> { T code(); }
    static class A extends Exception implements Marker<String> { public String code() { return "a"; } }
    static class B extends Exception implements Marker<String> { public String code() { return "b"; } }
    String use(boolean flag) {
        try { if (flag) throw new A(); else throw new B(); }
        catch (A | B e) { return e.code$0(); }
    }
}
"#;
    assert_eq!(constructor_target(generic), "public String code()");
}

/// 菱形构造在 `Box(T)` 和更具体的 `Box(CharSequence)` 之间按 JLS 15.12.2.5 选后者，
/// 和声明顺序无关；显式给出类型实参时 `T` 已经定下来，照常比较代换后的形参。
#[test]
fn diamond_constructor_picks_the_most_specific_overload() {
    let generic_first = r#"
class Main {
    static class Box<T> {
        Box(T value) {}
        Box(CharSequence value) {}
    }
    void f() { new Bo$0x<>("s"); }
}
"#;
    assert_eq!(constructor_target(generic_first), "Box(CharSequence value)");
    let concrete_first = r#"
class Main {
    static class Box<T> {
        Box(CharSequence value) {}
        Box(T value) {}
    }
    void f() { new Bo$0x<>("s"); }
}
"#;
    assert_eq!(
        constructor_target(concrete_first),
        "Box(CharSequence value)"
    );

    // 实参是形参类型的子类型
    let subtype = r#"
class Main {
    static class Base {}
    static class Sub extends Base {}
    static class G<T> {
        G(T value) {}
        G(Base value) {}
    }
    void f(Sub s) { new $0G<>(s); }
}
"#;
    assert_eq!(constructor_target(subtype), "G(Base value)");

    // 显式类型实参：`Box<String>` 时 `Box(T)` 是 `Box(String)`，更具体
    let explicit_string = r#"
class Main {
    static class Box<T> {
        Box(T value) {}
        Box(CharSequence value) {}
    }
    void f() { new Bo$0x<String>("s"); }
}
"#;
    assert_eq!(constructor_target(explicit_string), "Box(T value)");
    let explicit_object = r#"
class Main {
    static class Box<T> {
        Box(T value) {}
        Box(CharSequence value) {}
    }
    void f() { new Bo$0x<Object>("s"); }
}
"#;
    assert_eq!(
        constructor_target(explicit_object),
        "Box(CharSequence value)"
    );
}

/// Lombok 字段和它生成的访问器算一组：从字段或者任一访问器的调用处查引用，
/// 都列出字段的直接访问和全部访问器的调用点，setter 的调用算写入。
#[test]
fn references_of_lombok_field_include_accessor_calls() {
    let files = |cursor_in_foo: bool| {
        let (field, call) = if cursor_in_foo {
            ("private String ti$0tle;", "foo.getTitle()")
        } else {
            ("private String title;", "foo.getTi$0tle()")
        };
        format!(
            r#"
//- /demo/Foo.java
package demo;
import lombok.Data;
@Data
public class Foo {{
    {field}
    private int count;
    String raw() {{ return title; }}
}}
//- /demo/Bar.java
package demo;
public class Bar {{
    public void run() {{
        Foo foo = new Foo();
        String t = {call};
        foo.setTitle("x");
        int c = foo.getCount();
    }}
}}
"#
        )
    };
    for cursor_in_foo in [true, false] {
        let fx = fixture(&files(cursor_in_foo));
        let foo = fx.file_by_path("/demo/Foo.java").file_id;
        let refs = references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), true)
            .unwrap();
        let text = |file_id, range: TextRange| {
            let source = base_db::source_file(&fx.db, file_id).unwrap();
            source.text(&fx.db)[usize::from(range.start())..usize::from(range.end())].to_owned()
        };
        let found: Vec<(bool, String, bool)> = refs
            .iter()
            .filter(|r| !r.is_declaration)
            .map(|r| (r.file_id == foo, text(r.file_id, r.range), r.is_write))
            .collect();
        assert_eq!(
            found,
            vec![
                (true, "title".to_owned(), false),
                (false, "getTitle".to_owned(), false),
                (false, "setTitle".to_owned(), true),
            ],
            "{refs:?}"
        );
        assert_eq!(refs.iter().filter(|r| r.is_declaration).count(), 1);
    }
}

#[test]
fn references_classify_lombok_accessors() {
    let fx = fixture(
        r#"
//- /demo/Foo.java
package demo;
import lombok.Data;
@Data
public class Foo {
    private String ti$0tle;
    String raw() { return title; }
}
//- /demo/Bar.java
package demo;
public class Bar {
    void run(Foo foo) {
        String t = foo.getTitle();
        foo.setTitle("x");
    }
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("title".to_owned(), AccessKind::Read, UsageKind::Field),
            ("getTitle".to_owned(), AccessKind::Read, UsageKind::Getter),
            ("setTitle".to_owned(), AccessKind::Write, UsageKind::Setter),
        ]
    );
    assert_eq!(refs.iter().filter(|r| r.is_write).count(), 1);
}

#[test]
fn references_classify_lombok_builder_and_wither() {
    let fx = fixture(
        r#"
//- /demo/Foo.java
package demo;
import lombok.Builder;
import lombok.With;
@Builder
public class Foo {
    @With
    private String ti$0tle;
}
//- /demo/Bar.java
package demo;
public class Bar {
    Foo run(Foo foo) {
        Foo built = Foo.builder().title("x").build();
        return foo.withTitle("y");
    }
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("title".to_owned(), AccessKind::Write, UsageKind::Builder),
            (
                "withTitle".to_owned(),
                AccessKind::Write,
                UsageKind::Builder
            ),
        ]
    );
}

#[test]
fn references_classify_setter_method_reference_as_unknown() {
    let fx = fixture(
        r#"
//- /demo/Foo.java
package demo;
import lombok.Data;
@Data
public class Foo {
    private String ti$0tle;
}
//- /demo/Bar.java
package demo;
public class Bar {
    interface Setter { void set(Foo foo, String value); }
    Setter setter = Foo::setTitle;
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![(
            "setTitle".to_owned(),
            AccessKind::Unknown,
            UsageKind::Setter
        )]
    );
    assert!(!refs.iter().any(|r| r.is_write));
}

#[test]
fn references_classify_record_accessor() {
    let fx = fixture(
        r#"
record R(int x) {}
class Main {
    int f(R r) { return r.x$0(); }
}
"#,
    );
    let refs =
        references::find_all_refs(&fx.db, crate::WindowScope::All, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![("x".to_owned(), AccessKind::Read, UsageKind::Getter)]
    );
}

#[test]
fn parenthesized_lambda_argument_types_its_parameters() {
    let fx = fixture(
        r#"
interface Fn<T, R> { R apply(T t); }
class Main {
    static void use(Fn<String, Integer> f) {}
    void f() {
        use((s$0 -> s.length()));
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "String s");
}

#[test]
fn doubly_parenthesized_lambda_argument_of_a_generic_method_types_its_parameters() {
    let fx = fixture(
        r#"
interface Fn<T, R> { R apply(T t); }
class Main {
    static <T> void use(Fn<T, Integer> f, T t) {}
    void f() {
        use(((s$0 -> s.length())), "x");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "String s");
}

#[test]
fn parenthesized_lambda_constructor_argument_types_its_parameters() {
    let fx = fixture(
        r#"
interface Fn<T, R> { R apply(T t); }
class Box {
    Box(Fn<String, Integer> f) {}
}
class Main {
    void f() {
        new Box((s$0 -> { return s.length(); }));
    }
}
"#,
    );
    let result = hover::hover(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "String s");
}

#[test]
fn move_class_adds_import_for_on_demand_users() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
}
//- /c/Main.java
package c;

import app.util.*;

class Main { Strings value; }
"#,
    );
    let moved = fx.file_by_path("/app/util/Strings.java");
    let change = crate::move_class::move_to_package_checked(
        &fx.db,
        crate::WindowScope::All,
        moved.file_id,
        "app.text",
    )
    .expect("move should be allowed");
    let files = apply_change(&fx, &change);
    let main = files
        .iter()
        .find(|(path, _)| path == "/c/Main.java")
        .map(|(_, text)| text.as_str())
        .unwrap();
    assert!(main.contains("import app.text.Strings;"), "{main}");
}

#[test]
fn move_class_adds_all_on_demand_imports_in_one_edit() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
}
//- /app/util/Helper.java
package app.util;

public class Helper {
}
//- /c/Main.java
package c;

import app.util.*;

class Main { Strings a; Helper b; }
"#,
    );
    let moves = [
        (
            fx.file_by_path("/app/util/Strings.java").file_id,
            "app.text".to_owned(),
        ),
        (
            fx.file_by_path("/app/util/Helper.java").file_id,
            "app.text".to_owned(),
        ),
    ];
    let change = crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves)
        .expect("move should be allowed");
    let main = apply_change(&fx, &change)
        .into_iter()
        .find(|(path, _)| path == "/c/Main.java")
        .map(|(_, text)| text)
        .expect("/c/Main.java not edited");
    assert!(main.contains("import app.text.Helper;"), "{main}");
    assert!(main.contains("import app.text.Strings;"), "{main}");
}

#[test]
fn move_files_unchecked_still_edits_fully_qualified_references() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /c/Main.java
package c;
class Main { app.Dog dog; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    assert!(
        crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).is_err()
    );
    let change = crate::move_class::move_files(&fx.db, crate::WindowScope::All, &moves);
    let files = apply_change(&fx, &change);
    let dog = files
        .iter()
        .find(|(path, _)| path == "/app/Dog.java")
        .map(|(_, text)| text)
        .expect("/app/Dog.java not edited");
    assert!(dog.contains("package app.text;"), "{dog}");
}

#[test]
fn move_files_checked_refuses_fully_qualified_references() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /c/Main.java
package c;
class Main { app.Dog dog; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error =
        crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Fully-qualified") || m.contains("限定")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_package_private_types_used_elsewhere() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
class Dog {
}
//- /app/Main.java
package app;
class Main { Dog dog; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error =
        crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Package-private") || m.contains("包私有")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_nested_package_private_types_used_elsewhere() {
    let fx = fixture(
        r#"
//- /app/Outer.java
package app;
public class Outer {
    static class Inner {
    }
}
//- /app/Main.java
package app;
class Main { Outer.Inner inner; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Outer.java").file_id,
        "app.text".to_owned(),
    )];
    let error =
        crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Package-private") || m.contains("包私有")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_fully_qualified_static_calls() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
    public static Dog create() { return null; }
}
//- /c/Main.java
package c;
class Main { Object value = app.Dog.create(); }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error =
        crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Fully-qualified") || m.contains("限定")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_fully_qualified_self_references() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
    public static void use() {}
    void call() { app.Dog.use(); }
}
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error =
        crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Fully-qualified") || m.contains("限定")),
        "{error:?}"
    );
}

/// 在 rayon 线程上的查询里读类路径（模块声明、jar 里的资源）不能再排 rayon 任务：等这些任务
/// 时线程会去偷别的任务，偷到用另一个数据库句柄的查询时 salsa 报
/// `Cannot change database mid-query`。单线程的池里没人偷，留在队列里的任务读的时候一定还在，
/// 让出一次（`yield_local`）就会执行它。
mod class_path_reads_in_queries {
    use std::{
        path::Path,
        sync::{Arc, Mutex},
    };

    use base_db::{ResourceFile, SourceRootKind};
    use classfile::{ClassContainer, ClassPath, ModuleDescriptor};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    /// 读的时候让出一次，记下当前 rayon 线程的队列里有没有任务被执行。
    struct Probe {
        /// 记资源读取（否则记模块声明）
        resources: bool,
        pending: Arc<Mutex<Vec<Option<rayon::Yield>>>>,
    }

    impl Probe {
        fn record(&self) {
            let yielded = rayon::yield_local();
            self.pending.lock().unwrap().push(yielded);
        }
    }

    impl ClassContainer for Probe {
        fn display_name(&self) -> String {
            "probe".into()
        }
        fn path(&self) -> &Path {
            Path::new("/nonexistent/probe.jar")
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
        fn modules(&self) -> Vec<ModuleDescriptor> {
            if !self.resources {
                self.record();
            }
            Vec::new()
        }
        fn read_resource(&self, _: &str) -> Option<Vec<u8>> {
            if self.resources {
                self.record();
            }
            None
        }
    }

    fn check(resources: bool, source: &str, expect_reads: bool) {
        let kind = FileKind::Workspace {
            module: None,
            root: SourceRootKind::Main,
        };
        // 有 JDK（minicore）时才做语义诊断
        let files: Vec<_> = [("/p/A.java".to_string(), source.to_string())]
            .into_iter()
            .chain(test_fixture::split_fixture(test_fixture::MINICORE))
            .enumerate()
            .map(|(i, (path, text))| {
                let change = FileChange::at_path(&path, Arc::from(text.as_str()), kind);
                (FileId(i as u32), Some(change))
            })
            .collect();
        let config_id = FileId(files.len() as u32);
        let pending = Arc::new(Mutex::new(Vec::new()));
        let probe = || {
            Arc::new(Probe {
                resources,
                pending: pending.clone(),
            }) as Arc<dyn ClassContainer>
        };
        let mut host = AnalysisHost::new();
        host.apply_change(Change {
            files,
            class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
                vec![probe(), probe()],
            )))),
            resources: Some(Arc::new(vec![ResourceFile {
                file_id: config_id,
                name: "application.properties".into(),
                dir: "/p".into(),
                module: None,
                text: Arc::from("server.port=8080\n"),
            }])),
            ..Change::default()
        });
        // 设置文件的诊断要读 jar 里的元数据，模块导入要读模块声明
        let file = if resources { config_id } else { FileId(0) };
        let analysis = host.analysis(crate::WindowScope::All);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(move || {
            analysis
                .diagnostics(file, &DiagnosticsConfig::default())
                .unwrap()
        });
        let pending = pending.lock().unwrap();
        if !expect_reads {
            assert!(pending.is_empty(), "{pending:?}");
            return;
        }
        assert!(pending.len() >= 2, "{pending:?}");
        assert!(
            pending.iter().all(|p| *p == Some(rayon::Yield::Idle)),
            "{pending:?}"
        );
    }

    #[test]
    fn plain_java_skips_binary_modules() {
        check(
            false,
            "package p; import java.lang.String; class A { String s; }",
            false,
        );
    }

    #[test]
    fn modules() {
        check(
            false,
            "package p; import module java.base; class A {}",
            true,
        );
    }

    #[test]
    fn resources() {
        check(true, "package p; class A {}", true);
    }
}

/// A window with a `module-info.java` reads the module declarations of its own jars and of the JDK,
/// not those of the jars of other windows.
#[test]
fn module_declarations_are_read_from_the_jars_of_the_window() {
    use std::{
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use base_db::{SourceRootKind, WindowFiles, WindowProject};
    use classfile::{ClassContainer, ClassPath, ModuleDescriptor};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    struct Jar {
        path: PathBuf,
        jdk: bool,
        modules: &'static [&'static str],
        reads: AtomicUsize,
    }

    impl ClassContainer for Jar {
        fn display_name(&self) -> String {
            self.path.display().to_string()
        }
        fn path(&self) -> &Path {
            &self.path
        }
        fn is_jdk(&self) -> bool {
            self.jdk
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
        fn modules(&self) -> Vec<ModuleDescriptor> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let module = |name: &&str| ModuleDescriptor {
                name: (*name).to_owned(),
                ..Default::default()
            };
            self.modules.iter().map(module).collect()
        }
    }

    let jar = |name: &str, jdk, modules| {
        Arc::new(Jar {
            path: Path::new("/nonexistent").join(name),
            jdk,
            modules,
            reads: AtomicUsize::new(0),
        })
    };
    let jars = [
        jar("first.jar", false, &["shared"]),
        jar("second.jar", false, &["shared", "second"]),
        jar("far.jar", false, &["far"]),
        jar("jdk", true, &["java.base", "java.sql"]),
    ];
    let reads = || {
        let reads = jars.iter();
        reads
            .map(|jar| jar.reads.load(Ordering::Relaxed))
            .collect::<Vec<_>>()
    };
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    let mut files = vec![
        ("/one/module-info.java", "module one { requires shared; }"),
        ("/one/p/A.java", "package p; class A {}"),
        ("/two/module-info.java", "module two { requires far; }"),
        ("/two/q/B.java", "package q; class B {}"),
    ];
    let minicore = test_fixture::split_fixture(test_fixture::MINICORE);
    files.extend(minicore.iter().map(|(path, text)| (&path[..], &text[..])));
    let files = files.into_iter().enumerate().map(|(i, (path, text))| {
        let change = FileChange::at_path(path, Arc::from(text), kind);
        (FileId(i as u32), Some(change))
    });
    let containers = jars.iter().cloned().map(|jar| jar as _).collect();
    let class_path = ClassPath::build(containers);
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files: files.collect(),
        class_paths: Some(Arc::new(base_db::ClassPaths::single(class_path))),
        ..Change::default()
    });
    let window = |number, root: &str, libraries: &[u32]| {
        let project = WindowProject {
            libraries: libraries.iter().copied().collect(),
            ..Default::default()
        };
        let files = WindowFiles {
            roots: vec![root.into()],
            ..Default::default()
        };
        (number, Arc::new(project), files)
    };
    host.set_windows(vec![window(1, "/one", &[0, 1]), window(2, "/two", &[1, 2])]);

    let names = |window: u64, file: u32| {
        let analysis = host.analysis(host.window_scope(window));
        let config = DiagnosticsConfig::default();
        analysis.diagnostics(FileId(file), &config).unwrap();
        let graph = |db: &ide_db::RootDatabase| {
            let source = base_db::source_file(db, FileId(file)).unwrap();
            let graph = hir::module_graph(db, source);
            let shared = graph.get("shared").unwrap().container.clone();
            (graph.names(), shared.unwrap())
        };
        analysis.with_db(graph).unwrap()
    };
    let (modules, shared) = names(1, 1);
    assert_eq!(
        modules,
        ["java.base", "java.sql", "one", "second", "shared"]
    );
    assert!(shared.ends_with("first.jar"), "{shared:?}");
    assert_eq!(reads(), [1, 1, 0, 1]);
    let (modules, shared) = names(2, 3);
    assert_eq!(
        modules,
        ["far", "java.base", "java.sql", "second", "shared", "two"]
    );
    assert!(shared.ends_with("second.jar"), "{shared:?}");
    assert_eq!(reads(), [1, 1, 1, 1]);
}

/// 方法引用按固定个数找不到适用的重载时，按可变参数展开再找（JLS 15.13.1、15.12.2.4），
/// 不能退回第一个声明的重载。
#[test]
fn method_reference_to_overloaded_varargs_methods_uses_variable_arity() {
    for (source, want) in [
        (
            "interface One { void accept(String s); }\nclass Use {\n    void f(Integer... a) {}\n    void f(String... a) {}\n    One one = this::f$0;\n}\n",
            "void f(String... a)",
        ),
        (
            "interface Exec { void run(); }\nclass Use {\n    @SafeVarargs static <T> T m(java.util.Comparator<T> c, T... xs) { return null; }\n    @SafeVarargs static <T> T m(T... xs) { return null; }\n    Exec exec = Use::m$0;\n}\n",
            "@SafeVarargs static <T> T m(T... xs)",
        ),
        // commons-lang ObjectUtilsTest: `assertIllegalArgumentException(ObjectUtils::<String>median)`
        (
            "interface Executable { void execute() throws Throwable; }\nclass ObjectUtils {\n    @SafeVarargs static <T> T median(java.util.Comparator<T> c, T... items) { return null; }\n    @SafeVarargs static <T extends Comparable<? super T>> T median(T... items) { return null; }\n}\nclass ObjectUtilsTest {\n    static void assertIllegalArgumentException(Executable e) {}\n    void test() { assertIllegalArgumentException(ObjectUtils::<String>med$0ian); }\n}\n",
            "@SafeVarargs static <T extends Comparable<? super T>> T median(T... items)",
        ),
        // 元素类型也比：`f(String...)` 比 `f(String, Object...)` 具体
        (
            "interface Sam { void run(String s); }\nclass D {\n    static void f(String x, Object... xs) {}\n    static void f(String... xs) {}\n    Sam s = D::f$0;\n}\n",
            "static void f(String... xs)",
        ),
        // 以下防退化：固定个数适用的重载优先
        (
            "interface Two { void accept(String a, String b); }\nclass P {\n    static void g(String... a) {}\n    static void g(String a, Object b) {}\n    Two t = P::g$0;\n}\n",
            "static void g(String a, Object b)",
        ),
        // 要推断候选自己的类型参数才能判断时，保留原来的选择（javac 选 `f(Object...)`）
        (
            "interface Sam { void run(String s); }\nclass GenericBound {\n    static <T extends Number> void f(T x, T... xs) {}\n    static void f(Object... xs) {}\n    Sam task = GenericBound::f$0;\n}\n",
            "static void f(Object... xs)",
        ),
        // 写了类型实参时还要看类型参数的上界和个数，保留原来的选择（javac 选 `f(Object...)`）
        (
            "interface Sam { void run(String x); }\nclass P {\n    static <T extends String> void f(Object... x) {}\n    static <T extends Number> void f(String... x) {}\n    Sam s = P::<String>f$0;\n}\n",
            "static <T extends String> void f(Object... x)",
        ),
        // 目标类型带通配符时函数类型的形参是近似的，保留原来的选择（javac 选 `f(String...)`）
        (
            "class W {\n    static <T extends CharSequence> String f(String... xs) { return \"\"; }\n    static <T extends Number> Integer f(Object... xs) { return 0; }\n    interface Sam<T extends String, R> { R run(T x0); }\n    static <R> R use(Sam<?, R> f) { return null; }\n    String test() { var x = use(W::<String>f$0); return x.substring(0); }\n}\n",
            "static <T extends CharSequence> String f(String... xs)",
        ),
        // 原始接收者的成员签名要擦除，保留原来的选择（javac 选 `f(List<T>...)`）
        (
            "import java.util.List;\nclass RawReceiver<T> {\n    <U extends T> void f(List<T>... xs) {}\n    void f(Object... xs) {}\n    interface Sam { void run(List<String> x); }\n    static Sam bind(RawReceiver r) { return r::<String>f$0; }\n}\n",
            "<U extends T> void f(List<T>... xs)",
        ),
        // 隐藏了父类的可变参数方法，被隐藏的不在候选里，保留原来的选择（javac 选 `f(String[])`）
        (
            "class HideParent {\n    static void f(String... xs) {}\n    static void f(Number... ns) {}\n}\nclass Hide extends HideParent {\n    static void f(String[] xs) {}\n    static void f(Object x, Object... rest) {}\n    interface Sam { void run(String x); }\n    Sam s = Hide::f$0;\n}\n",
            "static void f(String[] xs)",
        ),
        // 目标是原始类型时函数类型的形参是近似的，保留原来的选择（javac 选 `f(List<String>)`）
        (
            "import java.util.List;\nclass RawTarget {\n    static <T> void f(List<String> x) {}\n    static void f(Object... xs) {}\n    interface Sam<T> { void run(List<T> x); }\n    Sam s = RawTarget::<String>f$0;\n}\n",
            "static <T> void f(List<String> x)",
        ),
        // 函数类型的形参是类型变量时前两个阶段的结论不可靠，保留原来的选择（javac 选 `f(int)`）
        (
            "class FixedGenericUnbox {\n    static void f(int x) {}\n    static void f(Number... xs) {}\n    interface Sam<T extends Integer> { void run(T x); }\n    static <T extends Integer> Sam<T> bind() { return FixedGenericUnbox::f$0; }\n}\n",
            "static void f(int x)",
        ),
    ] {
        let fx = fixture(source);
        let result = navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        assert_eq!(result.info.len(), 1, "{source}");
        let nav = &result.info[0];
        let target = slice(&fx, &nav.file, nav.full_range);
        assert!(target.starts_with(want), "{source}: {target}");
    }
}

/// #565：经由子类拿到的内部类（`Sub extends Base<String>` 里的 `Inner`）的成员按外层实参
/// 代换：悬停显示 `String`，`a.length()` 能跳转。
#[test]
fn inner_class_through_subclass_substitutes_outer_args() {
    let base = "
//- /p/Base.java
package p;
class Base<T> {
    class Inner {
        T get() { return null; }
    }
}
class Sub extends Base<String> {}
";
    for body in [
        "var a = new Inner().get();",
        "var a = this.new Inner().get();",
        "var a = new Sub().new Inner().get();",
        "Inner i = null; var a = i.get();",
        "Sub.Inner j = null; var a = j.get();",
        "Base<String>.Inner k = null; var a = k.get();",
    ] {
        let source = format!(
            "{base}//- /p/Use.java\npackage p;\nclass Use extends Sub {{\n    void f() {{\n        {body}\n        a.length();\n    }}\n}}\n"
        );
        let fx = fixture(&source);
        let hover =
            hover::hover(&fx.db, crate::WindowScope::All, position_at(&fx, "a = ")).unwrap();
        assert_eq!(hover.info.signature, "String a", "{body}");
        let result = navigation::goto_definition(
            &fx.db,
            crate::WindowScope::All,
            position_at(&fx, "length()"),
        )
        .unwrap_or_else(|| panic!("{body}: 没有跳转目标"));
        assert_eq!(result.info.len(), 1, "{body}");
        let nav = &result.info[0];
        assert_eq!(nav.kind, SymbolKind::Method, "{body}");
        assert_eq!(nav.container.as_deref(), Some("java.lang.String"), "{body}");
    }
}

#[test]
fn references_to_varargs_overload_include_method_reference() {
    let fx = fixture(
        "interface One { void accept(String s); }\nclass Use {\n    void f(Integer... a) {}\n    void f(String... a) {}\n    One one = this::f;\n}\n",
    );
    assert_eq!(
        reference_lines(&fx, "f(String", false),
        vec!["One one = this::f;"]
    );
    assert!(reference_lines(&fx, "f(Integer", false).is_empty());
}

#[test]
fn hover_long_float_constant_promotion_matches_java() {
    let fx = fixture(
        r#"
class LongFloatHover {
    static final boolean EQUAL = 1152921573326323713L == 1152921642045800448.0f;
    static final boolean SECOND = 1152921710765277183L == 1152921642045800448.0f;
    static final float DELTA = 1152921573326323713L - 1152921642045800448.0f;
}
"#,
    );
    for (name, expected) in [
        ("EQUAL", "static final boolean EQUAL = true"),
        ("SECOND", "static final boolean SECOND = true"),
        ("DELTA", "static final float DELTA = 0.0f"),
    ] {
        let result = hover::hover(&fx.db, crate::WindowScope::All, position_at(&fx, name)).unwrap();
        assert_eq!(result.info.signature, expected);
    }
}

/// #595：class 文件字段只有带 `ConstantValue` 属性时才是常量；`static final int X = 初始化方法()`
/// 不能当 switch 标签或注解值。字段来自 jar，注解类型和用法来自源码。
#[test]
fn binary_fields_without_constant_value_are_not_constant_expressions() {
    use std::{path::Path, sync::Arc};

    use classfile::{access, ClassContainer, ClassPath};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    struct Memory {
        classes: Vec<(String, Vec<u8>)>,
    }

    impl ClassContainer for Memory {
        fn display_name(&self) -> String {
            "memory".into()
        }
        fn path(&self) -> &Path {
            Path::new("/nonexistent/memory.jar")
        }
        fn class_names(&self) -> Vec<String> {
            self.classes.iter().map(|(name, _)| name.clone()).collect()
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            self.classes
                .iter()
                .find(|(name, _)| name == binary_name)
                .map(|(_, bytes)| bytes.clone())
        }
    }

    fn utf8(out: &mut Vec<u8>, text: &str) {
        out.push(1);
        out.extend((text.len() as u16).to_be_bytes());
        out.extend(text.as_bytes());
    }

    // `api/Consts`：三个没有 `ConstantValue` 的 final 字段，和一个带 `ConstantValue` 的 int。
    let mut class = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    class.extend(14u16.to_be_bytes());
    utf8(&mut class, "api/Consts"); // 1
    class.extend([7, 0, 1]); // 2
    utf8(&mut class, "java/lang/Object"); // 3
    class.extend([7, 0, 3]); // 4
    utf8(&mut class, "NOT_INT"); // 5
    utf8(&mut class, "I"); // 6
    utf8(&mut class, "NOT_STR"); // 7
    utf8(&mut class, "Ljava/lang/String;"); // 8
    utf8(&mut class, "BOXED"); // 9
    utf8(&mut class, "Ljava/lang/Integer;"); // 10
    utf8(&mut class, "GOOD"); // 11
    utf8(&mut class, "ConstantValue"); // 12
    class.push(3); // 13: Integer 3
    class.extend(3i32.to_be_bytes());
    class.extend(access::PUBLIC.to_be_bytes());
    class.extend(2u16.to_be_bytes());
    class.extend(4u16.to_be_bytes());
    class.extend(0u16.to_be_bytes()); // interfaces
    class.extend(4u16.to_be_bytes()); // fields
    let fields = [
        (5u16, 6u16, false),
        (7, 8, false),
        (9, 10, false),
        (11, 6, true),
    ];
    for (name, descriptor, has_constant) in fields {
        class.extend((access::PUBLIC | access::STATIC | access::FINAL).to_be_bytes());
        class.extend(name.to_be_bytes());
        class.extend(descriptor.to_be_bytes());
        if has_constant {
            class.extend(1u16.to_be_bytes()); // attributes_count
            class.extend(12u16.to_be_bytes()); // ConstantValue
            class.extend(2u32.to_be_bytes());
            class.extend(13u16.to_be_bytes());
        } else {
            class.extend(0u16.to_be_bytes());
        }
    }
    class.extend(0u16.to_be_bytes()); // methods
    class.extend(0u16.to_be_bytes()); // class attributes

    let source = r#"
//- /app/IntAnno.java
package app;
@interface IntAnno { int value(); }
//- /app/CaseInt.java
package app;
import api.Consts;
class CaseInt {
    static String f(int x) {
        return switch (x) { case Consts.NOT_INT -> "x"; default -> "o"; };
    }
}
//- /app/CaseStr.java
package app;
import api.Consts;
class CaseStr {
    static String f(String x) {
        return switch (x) { case Consts.NOT_STR -> "x"; default -> "o"; };
    }
}
//- /app/CaseBoxed.java
package app;
import api.Consts;
class CaseBoxed {
    static String f(int x) {
        return switch (x) { case Consts.BOXED -> "x"; default -> "o"; };
    }
}
//- /app/AnnoValue.java
package app;
import api.Consts;
@IntAnno(Consts.NOT_INT) class AnnoValue { }
//- /app/OkUse.java
package app;
import api.Consts;
@IntAnno(Consts.GOOD)
class OkUse {
    static String f(int x) {
        return switch (x) { case Consts.GOOD -> "x"; default -> "o"; };
    }
}
"#;
    let fixture_text = format!("{source}{}", test_fixture::MINICORE);
    let kind = FileKind::Workspace {
        module: None,
        root: base_db::SourceRootKind::Main,
    };
    let mut files = Vec::new();
    let mut ids = std::collections::HashMap::new();
    for (idx, (path, content)) in test_fixture::split_fixture(&fixture_text)
        .into_iter()
        .enumerate()
    {
        ids.insert(path.clone(), FileId(idx as u32));
        files.push((
            FileId(idx as u32),
            Some(FileChange::at_path(
                &path,
                Arc::from(content.as_str()),
                kind,
            )),
        ));
    }
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            vec![Arc::new(Memory {
                classes: vec![("api/Consts".to_owned(), class)],
            })],
        )))),
        ..Change::default()
    });
    let analysis = host.analysis(crate::WindowScope::All);
    let diags = |path: &str| {
        let file = ids[path];
        let text = analysis.file_text(file).unwrap().unwrap();
        analysis
            .diagnostics(file, &DiagnosticsConfig::default())
            .unwrap()
            .into_iter()
            .filter(|d| {
                matches!(
                    d.code,
                    ide_diagnostics::DiagnosticCode::NonConstantCaseLabel
                        | ide_diagnostics::DiagnosticCode::InvalidAnnotation
                )
            })
            .map(|d| text[usize::from(d.range.start())..usize::from(d.range.end())].to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(diags("/app/CaseInt.java"), ["Consts.NOT_INT"]);
    assert_eq!(diags("/app/CaseStr.java"), ["Consts.NOT_STR"]);
    assert_eq!(diags("/app/CaseBoxed.java"), ["Consts.BOXED"]);
    assert_eq!(diags("/app/AnnoValue.java"), ["Consts.NOT_INT"]);
    assert!(diags("/app/OkUse.java").is_empty());
}

/// #593：class 文件的构造器访问级别也要参与重载决议和诊断；包私有类型作为接收者时，
/// 选它声明的成员或继承来的 `Object` 方法都不能通过。同包使用和 public 重载仍然合法。
#[test]
fn binary_constructors_and_hidden_receiver_types_are_checked() {
    use std::{path::Path, sync::Arc};

    use classfile::{access, ClassContainer, ClassPath};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    struct Memory {
        classes: Vec<(String, Vec<u8>)>,
    }

    impl ClassContainer for Memory {
        fn display_name(&self) -> String {
            "memory".into()
        }
        fn path(&self) -> &Path {
            Path::new("/nonexistent/access.jar")
        }
        fn class_names(&self) -> Vec<String> {
            self.classes.iter().map(|(name, _)| name.clone()).collect()
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            self.classes
                .iter()
                .find(|(name, _)| name == binary_name)
                .map(|(_, bytes)| bytes.clone())
        }
    }

    fn utf8(out: &mut Vec<u8>, text: &str) {
        out.push(1);
        out.extend((text.len() as u16).to_be_bytes());
        out.extend(text.as_bytes());
    }

    /// 只有类头和若干方法的 class 文件；方法没有 `Code` 属性，分析用不到字节码。
    fn class(
        name: &str,
        super_name: &str,
        class_access: u16,
        methods: &[(u16, &str, &str)],
    ) -> Vec<u8> {
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        out.extend((5 + 2 * methods.len() as u16).to_be_bytes());
        utf8(&mut out, name); // 1
        out.extend([7, 0, 1]); // 2
        utf8(&mut out, super_name); // 3
        out.extend([7, 0, 3]); // 4
        for (_, method_name, descriptor) in methods {
            utf8(&mut out, method_name);
            utf8(&mut out, descriptor);
        }
        out.extend(class_access.to_be_bytes());
        out.extend(2u16.to_be_bytes());
        out.extend(4u16.to_be_bytes());
        out.extend(0u16.to_be_bytes()); // interfaces
        out.extend(0u16.to_be_bytes()); // fields
        out.extend((methods.len() as u16).to_be_bytes());
        for (idx, (method_access, _, _)) in methods.iter().enumerate() {
            out.extend(method_access.to_be_bytes());
            out.extend((5 + 2 * idx as u16).to_be_bytes());
            out.extend((6 + 2 * idx as u16).to_be_bytes());
            out.extend(0u16.to_be_bytes()); // method attributes
        }
        out.extend(0u16.to_be_bytes()); // class attributes
        out
    }

    let classes = vec![
        (
            "api/P".to_owned(),
            class(
                "api/P",
                "java/lang/Object",
                access::PUBLIC,
                &[
                    (0, "<init>", "(I)V"),
                    (access::PUBLIC, "<init>", "(Ljava/lang/String;)V"),
                ],
            ),
        ),
        (
            "api/Base".to_owned(),
            class(
                "api/Base",
                "java/lang/Object",
                access::PUBLIC | access::ABSTRACT,
                &[(0, "<init>", "(I)V")],
            ),
        ),
        (
            "api/Hidden".to_owned(),
            class(
                "api/Hidden",
                "java/lang/Object",
                0,
                &[(access::PUBLIC, "h", "()Ljava/lang/String;")],
            ),
        ),
        (
            "api/Factory".to_owned(),
            class(
                "api/Factory",
                "java/lang/Object",
                access::PUBLIC,
                &[(access::PUBLIC | access::STATIC, "make", "()Lapi/Hidden;")],
            ),
        ),
    ];

    let source = r#"
//- /app/UseNew.java
package app;
import api.P;
class UseNew {
    void bad() { P p = new P(1); }
    void ok() { P p = new P("s"); }
}
//- /app/Sub.java
package app;
import api.Base;
class Sub extends Base {
    Sub() { super(1); }
}
//- /app/UseDeclared.java
package app;
import api.Factory;
class UseDeclared {
    String bad() { return Factory.make().h(); }
}
//- /app/UseObject.java
package app;
import api.Factory;
class UseObject {
    String bad() { return Factory.make().toString(); }
}
//- /api/SamePackage.java
package api;
class SamePackage {
    void ok() {
        P p = new P(1);
        Factory.make().h();
    }
}
"#;
    let fixture_text = format!("{source}{}", test_fixture::MINICORE);
    let kind = FileKind::Workspace {
        module: None,
        root: base_db::SourceRootKind::Main,
    };
    let mut files = Vec::new();
    let mut ids = std::collections::HashMap::new();
    for (idx, (path, content)) in test_fixture::split_fixture(&fixture_text)
        .into_iter()
        .enumerate()
    {
        ids.insert(path.clone(), FileId(idx as u32));
        files.push((
            FileId(idx as u32),
            Some(FileChange::at_path(
                &path,
                Arc::from(content.as_str()),
                kind,
            )),
        ));
    }
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            vec![Arc::new(Memory { classes })],
        )))),
        ..Change::default()
    });
    let analysis = host.analysis(crate::WindowScope::All);
    let inaccessible = |path: &str| -> Vec<String> {
        let file = ids[path];
        let text = analysis.file_text(file).unwrap().unwrap();
        analysis
            .diagnostics(file, &DiagnosticsConfig::default())
            .unwrap()
            .into_iter()
            .filter(|d| d.code == ide_diagnostics::DiagnosticCode::InaccessibleMember)
            .map(|d| text[usize::from(d.range.start())..usize::from(d.range.end())].to_owned())
            .collect()
    };
    assert_eq!(inaccessible("/app/UseNew.java"), ["P"]);
    assert_eq!(inaccessible("/app/Sub.java"), ["super"]);
    assert_eq!(inaccessible("/app/UseDeclared.java"), ["h"]);
    assert_eq!(inaccessible("/app/UseObject.java"), ["toString"]);
    assert!(inaccessible("/api/SamePackage.java").is_empty());
}

/// #719：两个模块依赖同一个库的不同版本时，未导入类型的补全给出当前模块看得到的那一份，
/// 不因为索引里记的主副本属于另一个模块就漏掉。
#[test]
fn unimported_types_complete_from_the_module_library_version() {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use base_db::{
        Dependency, DependencyTarget, LibraryData, LibraryId, ModuleData, ModuleId, ProjectGraph,
        Scope, SourceRootKind,
    };
    use classfile::{access, ClassContainer, ClassPath};
    use ide_completion::CompletionConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind, FilePosition};

    struct Jar {
        path: PathBuf,
        class_name: &'static str,
    }

    impl ClassContainer for Jar {
        fn display_name(&self) -> String {
            self.path.display().to_string()
        }
        fn path(&self) -> &Path {
            &self.path
        }
        fn class_names(&self) -> Vec<String> {
            vec![self.class_name.to_owned()]
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            (binary_name == self.class_name).then(|| empty_class(binary_name))
        }
    }

    fn empty_class(name: &str) -> Vec<u8> {
        let utf8 = |out: &mut Vec<u8>, text: &str| {
            out.push(1);
            out.extend((text.len() as u16).to_be_bytes());
            out.extend(text.as_bytes());
        };
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52, 0, 5];
        utf8(&mut out, name); // 1
        out.extend([7, 0, 1]); // 2
        utf8(&mut out, "java/lang/Object"); // 3
        out.extend([7, 0, 3]); // 4
        out.extend(access::PUBLIC.to_be_bytes());
        out.extend([0, 2, 0, 4]); // this_class, super_class
        out.extend([0; 8]); // interfaces, fields, methods, attributes
        out
    }

    let jars = [
        ("/repo/web-2.jar", "web/RequestBody"),
        ("/repo/web-1.jar", "web/RequestBody"),
        ("/repo/other-only.jar", "hidden/RequestBodyHidden"),
    ];
    let module = |name: &str, libraries: &[u32]| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        compilations: Default::default(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: libraries
            .iter()
            .map(|&id| Dependency {
                target: DependencyTarget::Library(LibraryId(id)),
                scope: Scope::Compile,
            })
            .collect(),
        output_dirs: Vec::new(),
        encoding: None,
        replaced_jars: Vec::new(),
        repackaged_jars: Vec::new(),
        spring_active_profiles: None,
        rules: Default::default(),
        artifact: None,
        transitive_dependencies: false,
        source_sets: Vec::new(),
    };
    let project = ProjectGraph {
        modules: vec![module("other", &[0, 2]), module("app", &[1])],
        libraries: jars
            .iter()
            .map(|(path, _)| LibraryData {
                name: (*path).to_owned(),
                jar: PathBuf::from(path),
                sources: None,
            })
            .collect(),
        ..ProjectGraph::default()
    };
    let containers = jars
        .iter()
        .map(|&(path, class_name)| {
            Arc::new(Jar {
                path: PathBuf::from(path),
                class_name,
            }) as Arc<dyn ClassContainer>
        })
        .collect();

    let text = "class Main { void f() { RequestB } }";
    let file = FileId(0);
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files: vec![(
            file,
            Some(FileChange::at_path(
                "/app/Main.java",
                Arc::from(text),
                FileKind::Workspace {
                    module: Some(ModuleId(1)),
                    root: SourceRootKind::Main,
                },
            )),
        )],
        project: Some(Arc::new(project)),
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            containers,
        )))),
        ..Change::default()
    });
    let position = FilePosition {
        file_id: file,
        offset: ((text.find("RequestB").unwrap() + "RequestB".len()) as u32).into(),
    };
    let items = host
        .analysis(crate::WindowScope::All)
        .completions(position, &CompletionConfig::default())
        .unwrap()
        .items;
    let classes: Vec<_> = items
        .iter()
        .filter(|item| item.label.starts_with("RequestBody"))
        .map(|item| (item.label.as_str(), item.label_detail.as_deref()))
        .collect();
    assert_eq!(classes, [("RequestBody", Some(" (web)"))]);
}

/// jar 里的类没有某个成员类型时，先找继承来的和 import 进来的，别的版本的 jar 里的同名成员类型排在最后。
#[test]
fn nested_types_of_another_library_version_come_last() {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use base_db::{
        Dependency, DependencyTarget, LibraryData, LibraryId, ModuleData, ModuleId, ProjectGraph,
        Scope, SourceRootKind,
    };
    use classfile::{access, ClassContainer, ClassPath};

    use crate::{AnalysisHost, Change, DiagnosticsConfig, FileChange, FileId, FileKind};

    struct Jar {
        path: PathBuf,
        classes: Vec<(&'static str, Vec<u8>)>,
    }

    impl ClassContainer for Jar {
        fn display_name(&self) -> String {
            self.path.display().to_string()
        }
        fn path(&self) -> &Path {
            &self.path
        }
        fn class_names(&self) -> Vec<String> {
            self.classes
                .iter()
                .map(|(name, _)| (*name).to_owned())
                .collect()
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            let (_, bytes) = self.classes.iter().find(|(name, _)| *name == binary_name)?;
            Some(bytes.clone())
        }
    }

    const OBJECT: &str = "java/lang/Object";

    const NESTED: u16 = access::PUBLIC | access::STATIC;

    // 只有一个 `public static int` 字段的公有类；`Outer$Inner` 的修饰符是 `flags`。
    // `member`：class 文件里登记了、jar 里却没有的成员类型
    fn class_with(
        name: &'static str,
        superclass: &str,
        field: &str,
        flags: u16,
        member: Option<&str>,
    ) -> (&'static str, Vec<u8>) {
        fn utf8(out: &mut Vec<u8>, text: &str) {
            out.push(1);
            out.extend((text.len() as u16).to_be_bytes());
            out.extend(text.as_bytes());
        }
        let (outer, inner) = match member {
            Some(member) => (name, member),
            None => name.split_once('$').unwrap_or((name, "")),
        };
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52, 0, 13];
        for (text, class_of) in [(name, 1), (superclass, 3), (outer, 5)] {
            utf8(&mut out, text);
            out.extend([7, 0, class_of]);
        }
        for text in [field, "I", "InnerClasses", inner] {
            utf8(&mut out, text);
        }
        utf8(&mut out, &format!("{outer}${inner}"));
        out.extend([7, 0, 11]);
        out.extend(access::PUBLIC.to_be_bytes());
        out.extend([0, 2, 0, if name == OBJECT { 0 } else { 4 }]);
        out.extend([0, 0, 0, 1]); // interfaces, fields
        out.extend(NESTED.to_be_bytes());
        out.extend([0, 7, 0, 8, 0, 0]); // name, descriptor, attributes
        out.extend([0, 0]); // methods
        if inner.is_empty() {
            out.extend([0, 0]);
        } else {
            out.extend([0, 1, 0, 9, 0, 0, 0, 10, 0, 1, 0, 12, 0, 6, 0, 10]);
            out.extend(flags.to_be_bytes());
        }
        (name, out)
    }
    let class = |name, superclass, field| class_with(name, superclass, field, NESTED, None);

    let jars = [
        (
            "/repo/core-1.jar",
            vec![
                class("lib/Item", OBJECT, "v1"),
                class("lib/Item$Nest", OBJECT, "first"),
                class("lib/Item$Tuple", OBJECT, "first"),
                class("lib/Item$Gone", OBJECT, "first"),
                class("lib/Other", OBJECT, "v1"),
                class("lib/Other$Tuple", OBJECT, "first"),
                class("lib/Far", OBJECT, "v1"),
                class_with("lib/Far$Entry", OBJECT, "first", access::STATIC, None),
                class_with("lib/Far$Hidden", OBJECT, "first", access::PUBLIC, None),
                class("lib/Cut", OBJECT, "v1"),
                class("lib/Cut$Part", OBJECT, "first"),
            ],
        ),
        // `Nest` 搬到了父类里，`Tuple` 搬成了顶层类
        (
            "/repo/core-2.jar",
            vec![
                class("lib/Item", "lib/Base", "v2"),
                class("lib/Base", OBJECT, "base"),
                class("lib/Base$Nest", OBJECT, "second"),
                class("lib/zset/Tuple", OBJECT, "second"),
                class("lib/zset/Entry", OBJECT, "second"),
                class("lib/zset/Hidden", OBJECT, "second"),
                class("lib/Other", OBJECT, "v2"),
                class("lib/Far", "near/Base", "Hidden"),
                class("near/Base", OBJECT, "base"),
                class_with("near/Base$Entry", OBJECT, "base", access::STATIC, None),
                class_with(
                    "near/Base$Hidden",
                    OBJECT,
                    "base",
                    access::PROTECTED | access::STATIC,
                    None,
                ),
                // 这个 jar 里缺了 `Part` 的 class 文件
                class_with("lib/Cut", "lib/CutBase", "v2", NESTED, Some("Part")),
                class("lib/CutBase", OBJECT, "base"),
                class("lib/CutBase$Part", OBJECT, "base"),
            ],
        ),
        ("/repo/outer.jar", vec![class("split/Outer", OBJECT, "o")]),
        (
            "/repo/inner.jar",
            vec![class("split/Outer$Inner", OBJECT, "i")],
        ),
    ];
    let module = |name: &str, libraries: &[u32]| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        repackaged_jars: Vec::new(),
        artifact: None,
        compilations: Default::default(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: libraries
            .iter()
            .map(|&id| Dependency {
                target: DependencyTarget::Library(LibraryId(id)),
                scope: Scope::Compile,
            })
            .collect(),
        output_dirs: Vec::new(),
        encoding: None,
        replaced_jars: Vec::new(),
        spring_active_profiles: None,
        rules: Default::default(),
        transitive_dependencies: false,
        source_sets: Vec::new(),
    };
    let project = ProjectGraph {
        modules: vec![module("old", &[0]), module("new", &[1, 2, 3])],
        libraries: jars
            .iter()
            .map(|(path, _)| LibraryData {
                name: (*path).to_owned(),
                jar: PathBuf::from(path),
                sources: None,
            })
            .collect(),
        ..ProjectGraph::default()
    };
    let containers = jars
        .into_iter()
        .chain([("/jdk", vec![class(OBJECT, OBJECT, "unused")])])
        .map(|(path, classes)| {
            Arc::new(Jar {
                path: PathBuf::from(path),
                classes,
            }) as Arc<dyn ClassContainer>
        })
        .collect();

    let sources = [
        (
            "/old/Old.java",
            0,
            "class Old extends lib.Item { int a = Nest.first; int b = lib.Item.Tuple.first; }",
        ),
        (
            "/new/Inherited.java",
            1,
            "class Inherited { int a = lib.Item.Nest.second; }",
        ),
        (
            "/new/Imported.java",
            1,
            "import lib.zset.Tuple; class Imported extends lib.Item { int a = Tuple.second; }",
        ),
        // 别处都没有：照旧用找到的那一份
        (
            "/new/Last.java",
            1,
            "class Last extends lib.Item { int a = Gone.first; int b = lib.Item.Gone.first; }",
        ),
        (
            "/new/Local.java",
            1,
            "class Local { void test() { class Gone { int own; } class Sub extends lib.Item { \
             Gone make() { return new Gone(); } } } }",
        ),
        // 两个别的版本里的 `Tuple` 都排在按需导入的后面
        (
            "/new/OnDemand.java",
            1,
            "import static lib.Other.*; import lib.zset.*; \
             class OnDemand extends lib.Item { int a = Tuple.second; }",
        ),
        // `lib.Far` 继承不到 `near.Base` 里包私有的 `Entry`，它在 `near` 包里的子类也就继承不到
        (
            "/new/near/Near.java",
            1,
            "package near; import lib.zset.Entry; \
             class Near extends lib.Far { int a = Entry.second; }",
        ),
        // 静态导入的是字段：别的包里 protected 的成员类型带不进来
        (
            "/new/StaticImport.java",
            1,
            "import static lib.Far.Hidden; import lib.zset.*; \
             class StaticImport { int a = Hidden; Hidden b; int c = b.second; }",
        ),
        (
            "/new/Cut.java",
            1,
            "class Cut { int a = lib.Cut.Part.first; }",
        ),
        // 外层类和成员类型分在两个 jar 里，不是两个版本
        (
            "/new/Split.java",
            1,
            "class Split { int a = split.Outer.Inner.i; }",
        ),
    ];
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files: sources
            .iter()
            .enumerate()
            .map(|(id, &(path, module, text))| {
                let kind = FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                };
                let change = FileChange::at_path(path, Arc::from(text), kind);
                (FileId(id as u32), Some(change))
            })
            .collect(),
        project: Some(Arc::new(project)),
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            containers,
        )))),
        ..Change::default()
    });
    let analysis = host.analysis(crate::WindowScope::All);
    let wrong: Vec<_> = (0..sources.len())
        .flat_map(|file| {
            analysis
                .diagnostics(FileId(file as u32), &DiagnosticsConfig::default())
                .unwrap()
                .into_iter()
                .filter(|d| d.severity == ide_diagnostics::Severity::Error)
                .map(move |d| (sources[file].0, d.message))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// 静态导入指名的成员类型访问不到时，先看名字在别处有没有；都没有才指向它。
#[test]
fn inaccessible_member_type_of_a_static_import_comes_last() {
    let target = |others: &str, imports: &str| {
        let fx = fixture(&format!(
            "//- /lib/Widget.java\npackage lib;\npublic class Widget {{\n    \
             private static class Builder {{}}\n    public static int Builder;\n}}\n\
             //- /lib/Hidden.java\npackage lib;\npublic class Hidden {{\n    \
             static class Builder {{}}\n    public static int Builder() {{ return 0; }}\n}}\n\
             {others}//- /app/Use.java\npackage app;\n{imports}\nclass Use {{ Buil$0der b; }}\n"
        ));
        let result =
            navigation::goto_definition(&fx.db, crate::WindowScope::All, position(&fx)).unwrap();
        match &result.info[0].file {
            NavFile::Source(id) => {
                let file = fx.files.iter().find(|file| file.file_id == *id);
                file.unwrap().path.clone()
            }
            file => panic!("{file:?}"),
        }
    };
    let widget = "import static lib.Widget.Builder;";
    let hidden = "import static lib.Hidden.Builder;";
    let other = "//- /lib/Other.java\npackage lib;\npublic class Other { \
                 public static class Builder {} }\n";
    let same_package = "//- /app/Builder.java\npackage app;\nclass Builder {}\n";

    assert_eq!(target(same_package, widget), "/app/Builder.java");
    for imports in [
        format!("{widget} import static lib.Other.*;"),
        format!("{widget} import static lib.Other.Builder;"),
        format!("import static lib.Other.Builder; {widget}"),
    ] {
        assert_eq!(target(other, &imports), "/lib/Other.java", "{imports}");
    }
    assert_eq!(target("", widget), "/lib/Widget.java");
    assert_eq!(
        target("", &format!("{hidden} {widget}")),
        "/lib/Hidden.java"
    );
}

#[test]
fn rename_member_type_that_a_static_import_cannot_access() {
    let fx = fixture(
        "//- /lib/Widget.java\npackage lib;\npublic class Widget { \
         private static class Buil$0der { public int id; } }\n\
         //- /app/Use.java\npackage app;\nimport static lib.Widget.Builder;\n\
         class Use { Builder b; int f() { return b.id; } }\n",
    );
    let file = fx.file_by_path("/app/Use.java").source;
    let config = ide_diagnostics::DiagnosticsConfig::default();
    let codes: Vec<_> = ide_diagnostics::diagnostics(&fx.db, file, &config)
        .into_iter()
        .map(|d| d.code.as_str())
        .collect();
    assert!(codes.contains(&"inaccessible-member"), "{codes:?}");

    let change =
        crate::rename::rename(&fx.db, crate::WindowScope::All, position(&fx), "Row").unwrap();
    assert_eq!(
        apply_change(&fx, &change)[0].1,
        "package app;\nimport static lib.Widget.Row;\n\
         class Use { Row b; int f() { return b.id; } }\n"
    );
}

/// 光标处某个快速修复的所有候选：（标签，应用后的文件文本）。
fn assists_with_id(fx: &Fixture, id: &str) -> Vec<(String, String)> {
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    crate::assists::assists(&fx.db, range, crate::WindowScope::All)
        .into_iter()
        .filter(|a| a.id == id)
        .map(|a| {
            let text = apply_change(fx, &a.change)
                .pop()
                .map(|(_, text)| text)
                .unwrap_or_default();
            (a.label, text)
        })
        .collect()
}

const GENERATED_TABLE_DEF: &str =
    "/app/build/generated/sources/annotationProcessor/java/main/lib/Test1TableDef.java";

fn static_import_fixture(main: &str) -> Fixture {
    let mut fx = fixture(&format!(
        r#"
//- {GENERATED_TABLE_DEF}
package lib;

public class Test1TableDef {{
    public static final Test1TableDef TEST1 = new Test1TableDef();
    public static int count() {{ return 1; }}
    public static final int PACKAGE_ONLY_NO = 1;
    static final int HIDDEN = 2;
    private static final int SECRET = 3;
    public final int instance = 4;
}}
//- /app/src/main/java/app/Main.java
{main}
"#
    ));
    assign_source_roots(
        &mut fx,
        &[
            ("/app/src/main/java", base_db::SourceRootKind::Main),
            (
                "/app/build/generated/sources/annotationProcessor/java/main",
                base_db::SourceRootKind::Generated,
            ),
        ],
    );
    fx
}

/// #737：生成源码目录里的类声明了 `TEST1`，别处不加限定地用它时，在 "Create class" 旁边给出静态导入。
#[test]
fn enhanced_for_requires_list_semantics_and_a_fresh_element_name() {
    for source in [
        "class C { static class Indexed { int size(){return 2;} int get(int i){return i;} } int f(Indexed values){int sum=0;f$0or(int i=0;i<values.size();i++){sum+=values.get(i);}return sum;} }",
        "class C { static class Indexed implements Iterable<Integer> { int size(){return 2;} int get(int i){return i;} public java.util.Iterator<Integer> iterator(){return java.util.List.of(7,8).iterator();} } int f(Indexed values){int sum=0;f$0or(int i=0;i<values.size();i++){sum+=values.get(i);}return sum;} }",
        "class C { static class Words extends java.util.ArrayList<Object> { @Override public String get(int i){return \"value\";} } int f(Words values){int sum=0;f$0or(int i=0;i<values.size();i++){sum+=values.get(i).length();}return sum;} }",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "convert_to_enhanced_for").is_none(), "{source}");
    }
    let fx = fixture("class C { int f(int[] items,int item){int sum=0;f$0or(int i=0;i<items.length;i++){sum+=items[i];}return sum+item;} }");
    let text = assist(&fx, "convert_to_enhanced_for").unwrap();
    assert!(text.contains("for (int item_ : items)"), "{text}");
    let fx = fixture("class C { int f(java.util.List<Integer> values){int sum=0;f$0or(int i=0;i<values.size();i++){sum+=values.get(i);}return sum;} }");
    assert!(assist(&fx, "convert_to_enhanced_for").is_some());
    for source in [
        "class C { int f(java.util.List values){int sum=0;f$0or(int i=0;i<values.size();i++){sum+=values.get(i).toString().length();}return sum;} }",
        "class C { <T extends Number> int f(java.util.List<T> values){int sum=0;f$0or(int i=0;i<values.size();i++){sum+=values.get(i).intValue();}return sum;} }",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "convert_to_enhanced_for").is_some(), "{source}");
    }
    for ty in ["?", "? extends Number", "? super Integer"] {
        let fx = fixture(&format!("class C {{ int f(java.util.List<{ty}> values){{int sum=0;f$0or(int i=0;i<values.size();i++){{sum+=values.get(i).toString().length();}}return sum;}} }}"));
        assert!(assist(&fx, "convert_to_enhanced_for").is_none(), "{ty}");
    }
}

#[test]
fn assist_concat_loop_builder_preserves_conversion_and_atomic_append() {
    let nullable = fixture(
        r#"class Main { String f(){String s=null; for(int i=0;i<2;i++){s$0+="x";}return s;} }"#,
    );
    assert!(assist(&nullable, "concat_loop_to_builder").is_none());

    for (source, expected) in [
        (
            r#"class Main { String f(){String s="";for(int i=0;i<2;i++){s$0+=null;}return s;} }"#,
            r#"s.append((java.lang.Object) (null))"#,
        ),
        (
            r#"class Main { String f(char[] arr){String s="";for(int i=0;i<2;i++){s$0+=arr;}return s;} }"#,
            r#"s.append((java.lang.Object) (arr))"#,
        ),
        (
            r#"class Main { String fail(){throw new RuntimeException();} String f(){String s="prior";try{for(int i=0;i<2;i++){s$0+="p"+fail();}}catch(RuntimeException e){}return s;} }"#,
            r#"s.append("p"+fail())"#,
        ),
        (
            r#"class Main { String fail(){throw new RuntimeException();} String f(){String s="prior";try{for(int i=0;i<2;i++){s$0=s+"p"+fail();}}catch(RuntimeException e){}return s;} }"#,
            r#"s.append("" + ("p") + (fail()))"#,
        ),
        (
            r#"class Main { String f(String item){String s="";for(int i=0;i<2;i++){s$0+=item+", ";}return s;} }"#,
            r#"s.append(item).append(", ")"#,
        ),
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "concat_loop_to_builder").unwrap_or_else(|| panic!("{source}"));
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn assist_import_static_member_for_an_unresolved_constant() {
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    Object f() {\n        return TEST1$0.hashCode();\n    }\n}\n",
    );
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 1, "{found:?}");
    // 标签的语言是进程级设置，只核对成员的写法
    assert!(
        found[0].0.contains("`Test1TableDef.TEST1`"),
        "{}",
        found[0].0
    );
    assert_eq!(
        found[0].1,
        "package app;\n\nimport static lib.Test1TableDef.TEST1;\n\nclass Main {\n    Object f() {\n        return TEST1.hashCode();\n    }\n}\n\n"
    );
    // 和新建类并列
    assert!(
        !assists_with_id(&fx, "create_class").is_empty(),
        "create class stays offered"
    );
}

#[test]
fn assist_import_static_member_for_an_unresolved_method_call() {
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    int f() {\n        return cou$0nt();\n    }\n}\n",
    );
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].0.contains("`Test1TableDef.count`"),
        "{}",
        found[0].0
    );
    assert!(found[0]
        .1
        .contains("import static lib.Test1TableDef.count;"));
}

#[test]
fn assist_import_static_member_skips_what_cannot_be_imported() {
    for name in ["HIDDEN", "SECRET", "instance", "NOPE_MISSING"] {
        let fx = static_import_fixture(&format!(
            "package app;\n\nclass Main {{\n    Object f() {{\n        return {name}$0;\n    }}\n}}\n"
        ));
        let found = assists_with_id(&fx, "import_static_member");
        assert!(found.is_empty(), "{name}: {found:?}");
    }
    // 已经静态导入的名字能解析，不再提供
    let fx = static_import_fixture(
        "package app;\n\nimport static lib.Test1TableDef.TEST1;\n\nclass Main {\n    Object f() {\n        return TEST1$0;\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
    // 字段不能当方法调用，方法也不能当字段用
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    Object f() {\n        return TEST1$0();\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    Object f() {\n        return count$0;\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
}

#[test]
fn assist_import_static_member_names_the_owner_when_simple_names_clash() {
    let fx = fixture(
        r#"
//- /a/Consts.java
package a;

public class Consts {
    public static final int LIMIT = 1;
}
//- /b/Consts.java
package b;

public class Consts {
    public static final int LIMIT = 2;
}
//- /c/Hidden.java
package c;

class Hidden {
    public static final int LIMIT = 3;
}
//- /app/Main.java
package app;

class Main {
    int f() {
        return LIMIT$0;
    }
}
"#,
    );
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].0.contains("`a.Consts.LIMIT`"), "{}", found[0].0);
    assert!(found[1].0.contains("`b.Consts.LIMIT`"), "{}", found[1].0);
}

#[test]
fn replace_var_rejects_diamond_with_trivia_and_preserves_explicit_types() {
    for diamond in ["<>", "< >", "< /*type*/ >"] {
        let fx = fixture(&format!("import java.util.ArrayList; class C {{ String f() {{ Array$0List<String> values = new ArrayList{diamond}(); values.add(\"x\");return values.get(0); }} }}"));
        assert!(assist(&fx, "replace_type_with_var").is_none(), "{diamond}");
    }
    let fx = fixture("import java.util.ArrayList; class C { String f() { Array$0List<String> values = new ArrayList<String>(); values.add(\"x\");return values.get(0); } }");
    let text = assist(&fx, "replace_type_with_var").unwrap();
    assert!(
        text.contains("var values = new ArrayList<String>()"),
        "{text}"
    );
    let fx = fixture("import java.lang.annotation.*; @Target(ElementType.TYPE_USE) @interface TypeMarker {} class C { void f(){@TypeMarker Str$0ing value=\"x\";} }");
    assert!(assist(&fx, "replace_type_with_var").is_none());
    let fx = fixture("import java.lang.annotation.*; @Target(ElementType.LOCAL_VARIABLE) @interface LocalMarker {} class C { void f(){@LocalMarker Str$0ing value=\"x\";} }");
    let text = assist(&fx, "replace_type_with_var").unwrap();
    assert!(text.contains("@LocalMarker var value"), "{text}");
    let fx = fixture("import java.lang.annotation.*; import java.util.*; @Target(ElementType.TYPE_USE) @interface TypeMarker {} class C { void f(){Array$0List<@TypeMarker String> values=new ArrayList<String>();} }");
    assert!(assist(&fx, "replace_type_with_var").is_none());
}

#[test]
fn replace_var_preserves_resolved_suppress_warnings_annotation() {
    // MINICORE includes java.lang.SuppressWarnings with the JDK declaration
    // targets. The corresponding eval scenario uses actual JDK class data.
    for annotation in ["SuppressWarnings", "java.lang.SuppressWarnings"] {
        let fx = fixture(&format!(
            r#"import java.util.ArrayList; class C {{
                void f() {{
                    @{annotation}("unchecked") Array$0List<String> xs = new ArrayList<String>();
                }}
            }}"#
        ));
        let text = assist(&fx, "replace_type_with_var").unwrap();
        assert!(
            text.contains(&format!(r#"@{annotation}("unchecked") var xs"#)),
            "{text}"
        );
    }
    // A declaration named SuppressWarnings is not necessarily the JDK one.
    let fx = fixture(
        r#"import java.lang.annotation.*;
           @Target(ElementType.TYPE_USE) @interface SuppressWarnings { String value(); }
           class C {
               void f() {
                   @SuppressWarnings("unchecked") Str$0ing xs = "x";
               }
           }"#,
    );
    assert!(assist(&fx, "replace_type_with_var").is_none());
    let fx = fixture(
        r#"class C {
            void f() {
                @UnknownAnnotation Str$0ing xs = "x";
            }
        }"#,
    );
    assert!(assist(&fx, "replace_type_with_var").is_none());
}

#[test]
fn assist_import_static_member_skips_default_package_owners() {
    let fx = fixture(
        "//- /Util.java\npublic class Util {\n    public static final int LIMIT = 1;\n}\n//- /Main.java\nclass Main {\n    int f() {\n        return LIMIT$0;\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
}

/// Past eight owners, the same package comes first, then the workspace, then the name.
#[test]
fn assist_import_static_member_ranks_the_same_package_first() {
    let mut text = String::new();
    for i in 0..9 {
        text.push_str(&format!(
            "//- /a{i}/Consts.java\npackage a{i};\n\npublic class Consts {{\n    public static final int LIMIT = {i};\n}}\n"
        ));
    }
    text.push_str("//- /zz/Local.java\npackage zz;\n\npublic class Local {\n    public static final int LIMIT = 1;\n}\n");
    text.push_str("//- /zz/Main.java\npackage zz;\n\nclass Main {\n    int f() {\n        return LIMIT$0;\n    }\n}\n");
    let fx = fixture(&text);
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 8, "{found:?}");
    assert!(
        found[0].1.contains("import static zz.Local.LIMIT;"),
        "{}",
        found[0].1
    );
}

#[test]
fn catch_finally_adds_only_reachable_catches_in_proper_order() {
    let source = r#"
class A extends Exception {}
class B extends A {}
class Main {
    static void g() throws A {}
    void f() throws A {
        try { g(); } catch (B$0 e) {} finally {}
    }
}
"#;
    let text = assist(&fixture(source), "add_catch_clause").expect("reachable broader catch");
    assert!(text.contains("catch (B e) {} catch (A "), "{text}");
    assert!(text.contains("throw e1;"), "{text}");
    assert!(text.contains("} finally {}"), "{text}");
    let covered = fixture(
        r#"
class A extends Exception {}
class Main {
    static void g() throws A {}
    void f() { try { g(); } catch (Exception$0 e) {} }
}
"#,
    );
    assert!(assist(&covered, "add_catch_clause").is_none());
    let text = assist(&covered, "add_finally_block").unwrap();
    assert!(text.contains("catch (Exception e) {} finally {"), "{text}");
}

#[test]
fn catch_finally_splits_multi_catch_with_the_original_lub() {
    let source = r#"
class Base extends Exception {}
class A extends Base {}
class B extends Base {}
class Main {
    static void take(A e) {}
    static void take(Base e) {}
    static void g() throws A, B {}
    void f() {
        try { g(); } catch (A$0 | B e) { take(e); }
    }
}
"#;
    let text = assist(&fixture(source), "split_multi_catch").unwrap();
    assert!(text.contains("catch (A caught)"), "{text}");
    assert!(text.contains("catch (B caught)"), "{text}");
    assert_eq!(text.matches("final Base e = caught;").count(), 2, "{text}");
    assert_eq!(text.matches("take(e);").count(), 2, "{text}");
}

#[test]
fn catch_finally_splits_pure_rethrow_but_not_intersection_or_related_types() {
    let source = r#"
class A extends Exception {}
class B extends Exception {}
class Main {
    static void g() throws A, B {}
    void f() throws A, B { try { g(); } catch (A$0 | B e) { throw e; } }
}
"#;
    let text = assist(&fixture(source), "split_multi_catch").unwrap();
    assert!(
        text.contains("catch (A e) { throw e; } catch (B e) { throw e; }"),
        "{text}"
    );
    assert!(assist(&fixture(
        "class A extends Exception {} class B extends A {} class Main { void f() { try {} catch (A$0 | B e) {} } }"
    ), "split_multi_catch").is_none());
    assert!(assist(
        &fixture(
            r#"
interface Marker {}
class A extends Exception implements Marker {}
class B extends Exception implements Marker {}
class Main {
    static void g() throws A, B {}
    void f() { try { g(); } catch (A$0 | B e) { e.printStackTrace(); } }
}
"#
        ),
        "split_multi_catch"
    )
    .is_none());
}

#[test]
fn catch_finally_moves_only_safe_rethrow_to_throws() {
    let text = assist(
        &fixture(
            r#"
class A extends Exception {}
class Main {
    static void g() throws A {}
    private void f() {
        try { int local = 0; g(); } catch (A$0 e) { throw e; }
        int local = 1;
    }
}
"#,
        ),
        "catch_to_throws",
    )
    .unwrap();
    assert!(text.contains("private void f() throws A"), "{text}");
    assert!(text.contains("{ int local = 0; g(); }"), "{text}");
    assert!(!text.contains("catch (A e)"), "{text}");
    for source in [
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } catch (A$0 e) { e.printStackTrace(); } } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } catch (A$0 e) { throw e; } catch (Exception ex) {} } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { Runnable r = () -> { try { g(); } catch (A$0 e) { throw e; } }; } }",
        "class A extends Exception {} class Main { void g() throws A {} { try { g(); } catch (A$0 e) { throw e; } } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } /* keep */ catch (A$0 e) { throw e; } } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } catch (A$0 e) { throw e; } } void caller() { f(); } }",
    ] {
        assert!(
            assist(&fixture(source), "catch_to_throws").is_none(),
            "{source}"
        );
    }
}

#[test]
fn catch_finally_moves_private_unused_throws_to_explicit_wrapper() {
    let source = r#"
class A extends Exception {}
class Main {
    static void g() throws A {}
    private int f() throws A$0 { g(); return 42; }
}
"#;
    let text = assist(&fixture(source), "throws_to_catch").unwrap();
    assert!(
        text.contains("try { g(); return 42; } catch (A e)"),
        "{text}"
    );
    assert!(text.contains("throw new RuntimeException(e);"), "{text}");
    assert!(!text.contains("int f() throws"), "{text}");
}

#[test]
fn catch_finally_combines_only_equal_safe_adjacent_handlers() {
    let src = r#"
class A extends Exception {}
class B extends Exception {}
class Main {
    static void both() throws A, B {}
    void f() { try { both(); } catch (A$0 e) {} catch (B e) {} }
}
"#;
    let result = assist(&fixture(src), "combine_catch_blocks").unwrap();
    assert!(result.contains("catch (A | B e) {}"), "{result}");
    assert!(!result.contains("catch (B e)"), "{result}");
    let unsafe_src = src
        .replace("A$0 e) {}", "A$0 e) { e.printStackTrace(); }")
        .replace("B e) {}", "B e) { e.printStackTrace(); }");
    assert!(assist(&fixture(&unsafe_src), "combine_catch_blocks").is_none());
}

#[test]
fn catch_finally_splits_selected_alternative_and_adds_empty_finally() {
    let source = r#"
class A extends Exception {}
class B extends Exception {}
class C extends Exception {}
class Main { void fail() throws A, B, C {}
    void f() { try { fail(); } catch (A | B$0 | C e) {} }
}
"#;
    let text = assist(&fixture(source), "split_catch_alternative").unwrap();
    assert!(text.contains("catch (B e) {} catch (A | C e) {}"), "{text}");
    let text = assist(
        &fixture("class Main { void f() { tr$0y {} finally {} } }"),
        "add_catch_clause",
    )
    .unwrap();
    assert!(text.contains("catch (RuntimeException e)"), "{text}");
    assert!(text.contains("throw e;"), "{text}");
}

#[test]
fn catch_finally_fixes_unhandled_call_inside_existing_try() {
    let source = r#"
class A extends Exception {}
class Main { static void fail() throws A {}
    void work() { try { f$0ail(); } finally {} }
}
"#;
    let text = assist(&fixture(source), "add_catch_clause").unwrap();
    assert!(text.contains("catch (A e)"), "{text}");
    assert!(text.contains("throw new RuntimeException(e);"), "{text}");
    assert!(text.contains("} finally {}"), "{text}");
}

#[test]
fn catch_finally_moves_selected_rethrow_alternative_only() {
    let source = r#"
class A extends Exception {}
class B extends Exception {}
class Main { void fail() throws A, B {}
    private void work() throws B { try { fail(); } catch (A$0 | B e) { throw e; } }
}
"#;
    let moved = assist(&fixture(source), "catch_alternative_to_throws").unwrap();
    assert!(moved.contains("throws B, A"), "{moved}");
    assert!(moved.contains("catch (B e) { throw e; }"), "{moved}");
}

#[test]
fn assist_extract_variable_replace_all_skips_whole_statements() {
    // 夹在中间的 `g();` 是一条语句，换成名字就不合法了：不替换它（switch 语句的 `-> g();` 也一样）。
    let source = "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int x = g();\n        g();\n        switch (n) {\n            default -> g();\n        }\n        return x + g();\n    }\n}\n";
    let variants = extract_variable_at(source, "g()", 4);
    assert_eq!(
        variants[1].1,
        "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int g = g();\n        int x = g;\n        g();\n        switch (n) {\n            default -> g();\n        }\n        return x + g;\n    }\n}\n"
    );
    // switch 表达式里 `-> g();` 是值，照样替换；冒号形式的 `g();` 仍是语句。
    let source = "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int x = g();\n        return switch (n) {\n            default -> g();\n        };\n    }\n}\n";
    let variants = extract_variable_at(source, "g()", 1);
    assert_eq!(
        variants[1].1,
        "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int g = g();\n        int x = g;\n        return switch (n) {\n            default -> g;\n        };\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_keeps_colon_switch_statements() {
    // switch 表达式的冒号分支里 `g();` 仍是一条语句，不能换成名字。
    let source = "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int x = g();\n        int z = switch (n) {\n            default:\n                g();\n                yield 2;\n        };\n        return x + z + g();\n    }\n}\n";
    for index in 1..4 {
        for (label, text) in extract_variable_at(source, "g()", index) {
            assert!(
                !text.contains("        g;\n"),
                "第 {index} 处 {label}: {text}"
            );
        }
    }
    let variants = extract_variable_at(source, "g()", 3);
    assert_eq!(
        variants[1].1,
        "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int g = g();\n        int x = g;\n        int z = switch (n) {\n            default:\n                g();\n                yield 2;\n        };\n        return x + z + g;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_not_before_constructor_call() {
    // 声明不能放到 `this(...)` 前面：从后面选中时照旧从 `int a` 那条语句算。
    let source = "class Main {\n    static int sg() { return 1; }\n    static void use(int x) {}\n    Main(int a) {}\n    Main() {\n        this(sg());\n        int a = sg();\n        use(sg());\n    }\n}\n";
    let variants = extract_variable_at(source, "sg()", 2);
    assert_eq!(
        variants[1].1,
        "class Main {\n    static int sg() { return 1; }\n    static void use(int x) {}\n    Main(int a) {}\n    Main() {\n        this(sg());\n        int sg = sg();\n        int a = sg;\n        use(sg);\n    }\n}\n"
    );
}

/// A class that only an open library file declares is not on the class path: files of a module do not
/// see it, other library files and files outside the modules do.
#[test]
fn classes_of_open_library_files_are_not_visible_to_modules() {
    use base_db::{salsa::Setter, workspace, FileKind, ModuleId, SourceRootKind};
    use std::sync::Arc;

    let mut fx = fixture(
        r#"
//- /app/Single.java
import api.Gone;
class Single { Gone gone; }
//- /app/OnDemand.java
import api.*;
class OnDemand { Gone gone; }
//- /app/Members.java
import api.Gone.*;
class Members { Part part; }
//- /app/Static.java
import static api.Gone.make;
class Static { Object gone = make(); }
//- /app/Qualified.java
class Qualified { api.Gone gone; }
//- /loose/Loose.java
import api.Gone;
class Loose { Gone gone; }
//- /lib/api/User.java
package api;
public class User { Helper helper; Object gone = Gone.make(); }
//- /lib/api/Gone.java
package api;
public class Gone {
    public static Object make() { return null; }
    public static class Part {}
}
class Helper {}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    let mut without_library = files.clone();
    for file in &fx.files {
        let mut entry = files.get(file.file_id).unwrap();
        entry.kind = match &file.path {
            path if path.starts_with("/lib/") => FileKind::Library { container: None },
            path if path.starts_with("/app/") => FileKind::Workspace {
                module: Some(ModuleId(0)),
                root: SourceRootKind::Main,
            },
            _ => entry.kind,
        };
        if file.path.starts_with("/lib/") {
            without_library.remove(file.file_id);
        } else {
            without_library.insert(file.file_id, entry);
        }
        files.insert(file.file_id, entry);
    }
    let errors = |fx: &Fixture, dir: &str| {
        let files = fx.files.iter().filter(|file| file.path.starts_with(dir));
        let config = ide_diagnostics::DiagnosticsConfig::default();
        let messages = files.map(|file| {
            let all = ide_diagnostics::diagnostics(&fx.db, file.source, &config);
            all.into_iter().map(|d| d.message).collect::<Vec<_>>()
        });
        messages.collect::<Vec<_>>()
    };
    ws.set_files(&mut fx.db).to(Arc::new(without_library));
    let closed = [errors(&fx, "/app/"), errors(&fx, "/loose/")];
    assert_eq!(closed.concat().len(), 6);
    assert!(closed.concat().iter().all(|e| !e.is_empty()), "{closed:?}");

    ws.set_files(&mut fx.db).to(Arc::new(files));
    assert_eq!(errors(&fx, "/app/"), closed[0]);
    assert_eq!(errors(&fx, "/loose/"), [Vec::<String>::new()]);
    for needle in ["Helper helper", "Gone.make()"] {
        let position = position_at(&fx, needle);
        let target = navigation::goto_definition(&fx.db, crate::WindowScope::All, position);
        assert_eq!(target.unwrap().info.len(), 1, "{needle}");
    }
    let make = position_at(&fx, "make() {");
    let usages = references::find_all_refs(&fx.db, crate::WindowScope::All, make, false);
    let usages = usages.unwrap();
    assert_eq!(usages.len(), 2, "{usages:?}");
}

/// A module compiled with a class directory, whose classes are not in the index of the class path: a tab
/// with the source of one of them is all that is known about it.
#[test]
fn class_directories_leave_open_library_files_visible() {
    use base_db::{
        salsa::Setter, workspace, Compilation, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRootKind,
    };
    use std::sync::Arc;

    let mut fx = fixture(
        r#"
//- /app/User.java
import api.Same;
class User { int id = Same.id(); }
//- /lib/api/Same.java
package api;
public class Same { public static int id() { return 1; } }
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (file, kind) in fx.files.iter().zip([
        FileKind::Workspace {
            module: Some(ModuleId(0)),
            root: SourceRootKind::Main,
        },
        FileKind::Library { container: None },
    ]) {
        let mut entry = files.get(file.file_id).unwrap();
        entry.kind = kind;
        files.insert(file.file_id, entry);
    }
    ws.set_files(&mut fx.db).to(Arc::new(files));
    for (class_dirs, errors) in [(Vec::new(), 2), (vec!["/classes".into()], 0)] {
        let compilation = Compilation {
            class_dirs,
            ..Default::default()
        };
        let module = ModuleData {
            name: "app".to_owned(),
            root: "/app".into(),
            source_roots: Vec::new(),
            compilations: [compilation.clone(), compilation],
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            rules: Default::default(),
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        ws.set_project(&mut fx.db).to(Arc::new(ProjectGraph {
            modules: vec![module],
            ..Default::default()
        }));
        let config = ide_diagnostics::DiagnosticsConfig::default();
        let found = ide_diagnostics::diagnostics(&fx.db, fx.files[0].source, &config);
        assert_eq!(found.len(), errors, "{found:?}");
    }
}

/// A window without a project has no class path, not even the JDK: an open library file still finds the
/// types that the language itself refers to among the open library files.
#[test]
fn library_files_find_implicit_types_without_a_class_path() {
    use base_db::{salsa::Setter, workspace, ClassPaths, FileKind};
    use std::sync::Arc;

    let mut fx = fixture(
        r#"
//- /lib/java/lang/String.java
package java.lang;
public final class String {
    public String repeat(int count) { return this; }
    String twice() { return " ".repeat(2); }
}
//- /lib/java/lang/Iterable.java
package java.lang;
public interface Iterable<T> {
    default void each(Iterable<String> values) { values.fo; }
}
"#,
    );
    let ws = workspace(&fx.db);
    let all = (**ws.files(&fx.db)).clone();
    let mut files = all.clone();
    // The fixture brings sources of a small JDK
    for (id, mut entry) in all.iter() {
        files.remove(id);
        if fx.files.iter().any(|file| file.file_id == id) {
            entry.kind = FileKind::Library { container: None };
            files.insert(id, entry);
        }
    }
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_class_paths(&mut fx.db)
        .to(Arc::new(ClassPaths::default()));

    let call = position_at(&fx, "repeat(2)");
    let target = navigation::goto_definition(&fx.db, crate::WindowScope::All, call);
    assert_eq!(target.expect("definition").info.len(), 1);
    let declaration = position_at(&fx, "repeat(int");
    let usages = references::find_all_refs(&fx.db, crate::WindowScope::All, declaration, false);
    assert_eq!(usages.expect("usages").len(), 1);
    for (path, before, offered) in [
        ("/lib/java/lang/String.java", r#"" ".rep"#, "repeat"),
        ("/lib/java/lang/Iterable.java", "values.fo", "for"),
    ] {
        let file = fx.files.iter().find(|file| file.path == path).unwrap();
        let offset = file.source.text(&fx.db).find(before).unwrap() + before.len();
        let list = ide_completion::completions(
            &fx.db,
            file.source,
            syntax::TextSize::from(offset as u32),
            &ide_completion::CompletionConfig::default(),
            crate::WindowScope::All,
        );
        let found = list.items.iter().any(|item| item.lookup == offered);
        assert!(found, "{path}: {offered}");
    }
}

/// A loose file in a window without a project: with the source of a JDK class open it finds the class,
/// and the class finds its usage there, whichever was opened first.
#[test]
fn loose_files_find_classes_of_open_library_files_without_a_class_path() {
    use base_db::{salsa::Setter, workspace, ClassPaths, FileKind};
    use std::sync::Arc;

    for library_first in [true, false] {
        let mut fx = fixture(
            r#"
//- /loose/Test.java
class Test { boolean f(String text) { return Boolean.parseBoolean(text); } }
//- /lib/java/lang/Boolean.java
package java.lang;
public final class Boolean {
    public static boolean parseBoolean(String s) { return "true".equalsIgnoreCase(s); }
}
//- /lib/java/lang/String.java
package java.lang;
public final class String {
    public boolean equalsIgnoreCase(String other) { return true; }
}
"#,
        );
        let ws = workspace(&fx.db);
        let all = (**ws.files(&fx.db)).clone();
        let mut opened = all.clone();
        // The fixture brings sources of a small JDK
        for (id, _) in all.iter() {
            opened.remove(id);
        }
        ws.set_class_paths(&mut fx.db)
            .to(Arc::new(ClassPaths::default()));
        for library in [library_first, !library_first] {
            for file in &fx.files {
                if file.path.starts_with("/lib/") == library {
                    let mut entry = all.get(file.file_id).unwrap();
                    if library {
                        entry.kind = FileKind::Library { container: None };
                    }
                    opened.insert(file.file_id, entry);
                }
            }
            ws.set_files(&mut fx.db).to(Arc::new(opened.clone()));
            let call = fx
                .files
                .iter()
                .find(|file| file.path == "/loose/Test.java")
                .unwrap();
            // Ask in between, so that the second opening has answers to update
            ide_diagnostics::diagnostics(
                &fx.db,
                call.source,
                &ide_diagnostics::DiagnosticsConfig::default(),
            );
        }
        for needle in ["Boolean.parse", "parseBoolean(text)", "String text"] {
            let hover = hover::hover(&fx.db, crate::WindowScope::All, position_at(&fx, needle));
            assert!(hover.is_some(), "{needle}, library first: {library_first}");
        }
        for (needle, count) in [
            ("Boolean {", 1),
            ("parseBoolean(String", 1),
            ("String {", 3),
            ("equalsIgnoreCase(String", 1),
        ] {
            let at = position_at(&fx, needle);
            let usages = references::find_all_refs(&fx.db, crate::WindowScope::All, at, false);
            let found = usages.map_or(0, |usages| usages.len());
            assert_eq!(found, count, "{needle}, library first: {library_first}");
        }
    }
}

/// A project for which no JDK was found has no diagnostics about types, and an open tab with the source of a
/// JDK class does not make it look as if there were one.
#[test]
fn open_jdk_source_does_not_stand_for_a_jdk() {
    use base_db::{salsa::Setter, workspace, ClassPaths, FileKind, ModuleId, SourceRootKind};
    use std::sync::Arc;

    let mut fx = fixture(
        r#"
//- /app/User.java
import java.util.List;
class User { String name; Object key; List<String> names; int size() { return name.length(); } }
//- /lib/java/lang/Object.java
package java.lang;
public class Object {}
//- /lib/java/lang/String.java
package java.lang;
public final class String { public int length() { return 0; } }
"#,
    );
    let ws = workspace(&fx.db);
    let all = (**ws.files(&fx.db)).clone();
    let mut files = all.clone();
    // The fixture brings sources of a small JDK
    for (id, _) in all.iter() {
        files.remove(id);
    }
    let user = fx.files[0].source;
    ws.set_class_paths(&mut fx.db)
        .to(Arc::new(ClassPaths::default()));
    for file in &fx.files {
        let mut entry = all.get(file.file_id).unwrap();
        entry.kind = if file.path.starts_with("/lib/") {
            FileKind::Library { container: None }
        } else {
            FileKind::Workspace {
                module: Some(ModuleId(0)),
                root: SourceRootKind::Main,
            }
        };
        files.insert(file.file_id, entry);
        ws.set_files(&mut fx.db).to(Arc::new(files.clone()));
        let config = ide_diagnostics::DiagnosticsConfig::default();
        let found = ide_diagnostics::diagnostics(&fx.db, user, &config);
        let messages: Vec<_> = found.into_iter().map(|d| d.message).collect();
        assert_eq!(messages, Vec::<String>::new(), "after {}", file.path);
    }
}

#[test]
fn fix_all_does_not_change_stream_evaluation_or_drop_static_receiver_effects() {
    let fx = fixture(
        r#"
import java.util.List;
import java.util.stream.Stream;
class Main {
    static String receiver() { throw new RuntimeException(); }
    void f(Stream<String> stream, List<String> names) {
        boolean present = stream.filter(s -> s == null).findFirst().isPresent();
        names.stream().forEach(s -> System.out.println(s));
        String evaluated = "n=" + receiver().valueOf(1);
        String safe = "n=" + String.valueOf(1);
        System.out.println(evaluated + safe + present);
    }
}
"#,
    );
    let fix = crate::assists::fix_all(&fx.db, fx.file().file_id).expect("safe valueOf edit");
    let text = apply_change(&fx, &fix.change).remove(0).1;
    assert!(
        text.contains("stream.filter(s -> s == null).findFirst().isPresent()"),
        "{text}"
    );
    assert!(text.contains("names.stream().forEach"), "{text}");
    assert!(text.contains("receiver().valueOf(1)"), "{text}");
    assert!(text.contains("String safe = \"n=\" + 1;"), "{text}");
}

#[test]
fn fix_all_preserves_array_dimension_annotations_and_comments() {
    let fx = fixture(
        r#"
//- /app/Main.java
package app;
class Main {
    @interface A {}
    @interface B {}
    int value @A [];
    int @B [] matrix[];
    int method() @A [] { return null; }
    void f(int x @B [], int y[]) {
        int local[/* keep */] = new int[1];
    }
    int @A[] multi @B [] /* dimension */ [];
}
"#,
    );
    let fix = crate::assists::fix_all(&fx.db, fx.files[0].file_id)
        .expect("C-style array dimensions should be moved");
    let text = apply_change(&fx, &fix.change).remove(0).1;
    for expected in [
        "int @A [] value;",
        "int[] @B [] matrix;",
        "int @A [] method()",
        "void f(int @B [] x, int[] y)",
        "int[/* keep */] local = new int[1];",
        "int @B [] /* dimension */ [] @A[] multi;",
    ] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }
}

#[test]
fn switch_expression_preserves_assignment_target_evaluation_and_binding() {
    let unsafe_receivers = [
        "class C { C box; int value; int select(){box=new C();return 0;} void f(){sw$0itch(select()){case 0: box.value=1;break;default:box.value=2;}} }",
        "class C { String target; void f(Object obj){sw$0itch(obj){case String target:target=\"local\";break;default:target=\"field\";}} }",
        "class C { void f(Object obj){sw$0itch(obj){case String target:target=\"local\";break;default:throw new IllegalStateException();}} }",
    ];
    for source in unsafe_receivers {
        let fx = fixture(source);
        assert!(assist(&fx, "switch_to_expression").is_none(), "{source}");
    }
    let safe = [
        "class C { int f(int n){int r;sw$0itch(n){case 0:r=1;break;default:r=2;}return r;} }",
        "class C { int field; void f(int n){sw$0itch(n){case 0:this.field=1;break;default:this.field=2;}} }",
        "class C { int field; void f(int n){sw$0itch(n){case 0:field=1;break;default:field=2;}} }",
        "class C { int f(int n){sw$0itch(n){case 0:return 1;default:return 2;}} }",
    ];
    for source in safe {
        let fx = fixture(source);
        assert!(assist(&fx, "switch_to_expression").is_some(), "{source}");
    }
}

/// Twice the length must not take many times as long: the type of a call is asked for at every link.
#[test]
fn inference_time_grows_with_the_length_of_the_code() {
    let chain = |n: usize| {
        format!(
            "class C {{ C next() {{ return this; }} C f(boolean b) {{ return (b ? this : this){}; }} }}",
            ".next()".repeat(n)
        )
    };
    let captures = |n: usize| {
        format!(
            "import java.util.List; class C {{ static <T> List<? extends T> items(List<? extends T> x) {{ return null; }} \
             static <T> List<T> copy(List<T> l) {{ return l; }} List<String> f(List<String> l) {{ return {}l{}; }} }}",
            "copy(items(".repeat(n),
            "))".repeat(n)
        )
    };
    let typed_lambdas = |n: usize| {
        let open: String = (0..n).map(|i| format!("j((C x{i}) -> ")).collect();
        format!(
            "import java.util.function.Function; class C {{ static <T> T j(Function<T, T> f) {{ return null; }} \
             C f() {{ return {open}this{}; }} }}",
            ")".repeat(n)
        )
    };
    let receivers = |n: usize| {
        format!(
            "import java.util.function.Supplier; class C {{ static <T> T f(Supplier<T> s) {{ return s.get(); }} \
             C n() {{ return this; }} C m() {{ return {}this{}; }} }}",
            "f(".repeat(n),
            "::n)".repeat(n)
        )
    };
    let time = |source: String| {
        let fx = fixture(&source);
        let start = std::time::Instant::now();
        ide_diagnostics::diagnostics(
            &fx.db,
            fx.file().source,
            &ide_diagnostics::DiagnosticsConfig::default(),
        );
        start.elapsed()
    };
    let grows = |source: &dyn Fn(usize) -> String, longest: usize| {
        let (mut n, mut last) = (8, time(source(8)));
        while n < longest {
            n *= 2;
            let now = time(source(n));
            let limit = last * 10 + std::time::Duration::from_millis(500);
            assert!(now < limit, "{n}: {now:?}, half of it: {last:?}");
            last = now;
        }
    };
    grows(&chain, 64);
    grows(&captures, 32);
    grows(&typed_lambdas, 32);
    grows(&receivers, 32);
}
