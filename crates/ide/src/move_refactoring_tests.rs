//! Move (F6) 的测试。

use test_fixture::fixture;

struct Applied {
    files: Vec<(String, String)>,
    creates: Vec<(String, String)>,
    renames: Vec<String>,
}

fn apply(fx: &test_fixture::Fixture, change: &crate::SourceChange) -> Applied {
    let mut files = Vec::new();
    for (file_id, edits) in &change.edits {
        let file = fx
            .files
            .iter()
            .find(|file| file.file_id == *file_id)
            .expect("edit outside the fixture");
        let mut text = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            text.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        files.push((file.path.clone(), text));
    }
    files.sort();
    let creates = change
        .file_creates
        .iter()
        .map(|(_, name, content)| (name.clone(), content.clone()))
        .collect();
    let renames = change
        .file_renames
        .iter()
        .map(|(_, name)| name.clone())
        .collect();
    Applied {
        files,
        creates,
        renames,
    }
}

fn text<'a>(applied: &'a Applied, path: &str) -> &'a str {
    applied
        .files
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, text)| text.as_str())
        .unwrap_or_else(|| panic!("{path} not edited: {:?}", applied.files))
}

fn at(fx: &test_fixture::Fixture, needle: &str) -> crate::FilePosition {
    for file in &fx.files {
        let text = file.source.text(&fx.db).to_string();
        if let Some(found) = text.find(needle) {
            return crate::FilePosition {
                file_id: file.file_id,
                offset: syntax::TextSize::from((found + 1) as u32),
            };
        }
    }
    panic!("{needle} not found");
}

fn choice(kind: &str, id: &str) -> crate::MoveChoice {
    crate::MoveChoice {
        kind: kind.to_owned(),
        id: id.to_owned(),
    }
}

#[test]
fn static_method_moves_and_rewrites_calls() {
    let fx = fixture(
        r#"
//- /a/Source.java
package a;
public class Source {
    public static int util(int x) { return x + 1; }
    int local() { return util(1); }
}
//- /b/Target.java
package b;
public class Target {
}
//- /c/Main.java
package c;
import static a.Source.util;
class Main {
    int run() { return util(2) + a.Source.util(3); }
}
"#,
    );
    let position = at(&fx, "util(int x)");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert_eq!(info.kind, crate::MoveKind::StaticMember);
    assert!(
        info.destinations.iter().any(|d| d.id == "b.Target"),
        "{info:?}"
    );
    let (change, warnings) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "b.Target")).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let target = text(&applied, "/b/Target.java");
    assert!(target.contains("public static int util(int x)"), "{target}");
    let main = text(&applied, "/c/Main.java");
    assert!(main.contains("import static b.Target.util;"), "{main}");
    assert!(main.contains("util(2)"), "{main}");
    assert!(main.contains("Target.util(3)"), "{main}");
    let source = text(&applied, "/a/Source.java");
    assert!(!source.contains("static int util"), "{source}");
    assert!(source.contains("Target.util(1)"), "{source}");
}

#[test]
fn nested_type_moves_to_another_class() {
    let fx = fixture(
        r#"
class Outer {
    static class Inner {
        int value() { return 1; }
    }
    Inner make() { return new Inner(); }
}
class Target {
}
"#,
    );
    let position = at(&fx, "class Inner");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert_eq!(info.kind, crate::MoveKind::Type);
    assert!(info.destinations.iter().any(|d| d.kind == "newFile"));
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "Target")).unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("class Target"), "{main}");
    assert_eq!(main.matches("class Inner").count(), 1, "{main}");
    assert!(main.contains("Target.Inner make()"), "{main}");
    assert!(main.contains("new Target.Inner()"), "{main}");
}

#[test]
fn nested_type_moves_to_a_new_file() {
    let fx = fixture(
        r#"
package app;
class Outer {
    static class Inner {
        int value() { return 1; }
    }
    Inner make() { return new Inner(); }
}
"#,
    );
    let position = at(&fx, "class Inner");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("newFile", "newFile"))
            .unwrap();
    let applied = apply(&fx, &change);
    assert_eq!(applied.creates.len(), 1);
    let (name, content) = &applied.creates[0];
    assert_eq!(name, "Inner.java");
    assert!(content.contains("package app;"), "{content}");
    assert!(content.contains("class Inner"), "{content}");
    let main = text(&applied, "/Main.java");
    assert!(!main.contains("class Inner"), "{main}");
    assert!(
        main.contains("app.Inner make()") || main.contains("Inner make()"),
        "{main}"
    );
}

#[test]
fn file_moves_to_another_package() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
    int bark() { return 1; }
}
//- /app/Main.java
package app;
class Main {
    int run(Dog dog) { return dog.bark(); }
}
"#,
    );
    let position = at(&fx, "class Dog");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert!(
        info.destinations
            .iter()
            .any(|d| d.kind == "package" && d.id == "app"),
        "{info:?}"
    );
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("package", "app.text"))
            .unwrap();
    let applied = apply(&fx, &change);
    assert_eq!(applied.renames, vec!["text/Dog.java".to_owned()]);
    let dog = text(&applied, "/app/Dog.java");
    assert!(dog.contains("package app.text;"), "{dog}");
    let main = text(&applied, "/app/Main.java");
    assert!(main.contains("import app.text.Dog;"), "{main}");
}

#[test]
fn instance_method_moves_to_a_parameter() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(B b) { return value + b.other(); }
    int call() { return m(new B()); }
}
class B {
    int other() { return 2; }
}
class Main {
    int run(A a, B b) { return a.m(b); }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert_eq!(info.kind, crate::MoveKind::InstanceMethod);
    assert!(
        info.destinations
            .iter()
            .any(|d| d.kind == "parameter" && d.id == "parameter:b"),
        "{info:?}"
    );
    let (change, warnings) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:b"))
            .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("class B"), "{main}");
    assert!(main.contains("int m(A a)"), "{main}");
    assert!(main.contains("a.value"), "{main}");
    assert!(main.contains("b.m(a)"), "{main}");
}

#[test]
fn instance_method_moves_to_a_field() {
    let fx = fixture(
        r#"
class A {
    B target = new B();
    int value;
    int m(int x) { return value + x; }
}
class B {
}
class Main {
    int run(A a) { return a.m(3); }
}
"#,
    );
    let position = at(&fx, "int m(int x)");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert!(
        info.destinations
            .iter()
            .any(|d| d.kind == "field" && d.id == "field:target"),
        "{info:?}"
    );
    let (change, warnings) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("field", "field:target"))
            .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("int m(A a, int x)"), "{main}");
    assert!(main.contains("a.value"), "{main}");
    assert!(main.contains("a.target.m(a, 3)"), "{main}");
}

#[test]
fn instance_method_locals_keep_their_names() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(B b) {
        int a = value;
        B local = b;
        return a + local.other();
    }
}
class B {
    int other() { return 2; }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let (change, warnings) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:b"))
            .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("return a +"), "{main}");
    assert!(
        main.contains("local.other()") || main.contains("other()"),
        "{main}"
    );
    assert!(!main.contains("a.a"), "{main}");
    assert!(!main.contains("local.local"), "{main}");
}

#[test]
fn nested_class_gains_static_when_moved() {
    let fx = fixture(
        r#"
class Outer {
    class Inner {
        static int y;
    }
}
class Target {
}
"#,
    );
    let position = at(&fx, "class Inner");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "Target")).unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("static class Inner"), "{main}");
}

#[test]
fn type_ref_suffix_is_not_duplicated() {
    let fx = fixture(
        r#"
class Outer {
    static class Inner {
        static class Deep {
        }
    }
    Outer.Inner.Deep make() { return null; }
}
class Target {
}
"#,
    );
    let position = at(&fx, "class Inner");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "Target")).unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("Target.Inner.Deep"), "{main}");
    assert!(!main.contains("Inner.Inner"), "{main}");
}

#[test]
fn static_import_keeps_its_suffix() {
    let fx = fixture(
        r#"
//- /p/Outer.java
package p;
public class Outer {
    public static class Inner {
        public static int f = 1;
    }
}
//- /b/Target.java
package b;
public class Target {
}
//- /q/Main.java
package q;
import static p.Outer.Inner.f;
class Main {
    int run() { return f; }
}
"#,
    );
    let position = at(&fx, "class Inner");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "b.Target")).unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/q/Main.java");
    assert!(main.contains("import static b.Target.Inner.f;"), "{main}");
}

#[test]
fn interface_default_is_dropped_in_a_class() {
    let fx = fixture(
        r#"
interface I {
    default int m(B b) { return b.other(); }
}
class B {
    int other() { return 2; }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:b"))
            .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(!main.contains("default int m"), "{main}");
}

#[test]
fn private_method_moved_to_an_interface_gains_default() {
    let fx = fixture(
        r#"
class A {
    int value;
    private int m(I i) { return value; }
}
interface I {
}
class Main {
    int run(A a, I i) { return a.m(i); }
}
"#,
    );
    let position = at(&fx, "int m(I i)");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:i"))
            .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("default"), "{main}");
    assert!(!main.contains("private int m"), "{main}");
}

#[test]
fn moved_body_qualifies_static_imports() {
    let fx = fixture(
        r#"
//- /a/Source.java
package a;
import static b.Helpers.helper;
public class Source {
    public static int util() { return helper(); }
}
//- /b/Helpers.java
package b;
public class Helpers {
    public static int helper() { return 3; }
}
//- /c/Target.java
package c;
public class Target {
}
"#,
    );
    let position = at(&fx, "util()");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "c.Target")).unwrap();
    let applied = apply(&fx, &change);
    let target = text(&applied, "/c/Target.java");
    assert!(
        target.contains("Helpers.helper()") || target.contains("import static b.Helpers.helper"),
        "{target}"
    );
}

#[test]
fn new_file_colliding_with_an_existing_type_is_refused() {
    let fx = fixture(
        r#"
package app;
//- /app/Inner.java
package app;
class Inner {
}
//- /app/Outer.java
package app;
class Outer {
    static class Inner {
    }
}
"#,
    );
    // The nested Inner is in Outer.java; find its position directly.
    let position = {
        let file = fx
            .files
            .iter()
            .find(|file| file.path == "/app/Outer.java")
            .unwrap();
        let text = file.source.text(&fx.db).to_string();
        let found = text.find("class Inner").unwrap();
        crate::FilePosition {
            file_id: file.file_id,
            offset: syntax::TextSize::from((found + 1) as u32),
        }
    };
    let error = crate::move_refactoring::move_edit(&fx.db, position, &choice("newFile", "newFile"))
        .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("already") || m.contains("已")),
        "{error:?}"
    );
}

#[test]
fn package_move_with_fully_qualified_refs_is_refused() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /c/Main.java
package c;
class Main {
    app.Dog dog;
}
"#,
    );
    let position = at(&fx, "class Dog");
    let error =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("package", "app.text"))
            .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("fully") || m.contains("限定")),
        "{error:?}"
    );
}

#[test]
fn package_move_adds_import_for_on_demand_users() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /c/Main.java
package c;
import app.*;
class Main {
    Dog dog;
}
"#,
    );
    let position = at(&fx, "class Dog");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("package", "app.text"))
            .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/c/Main.java");
    assert!(main.contains("import app.text.Dog;"), "{main}");
}

#[test]
fn package_private_type_with_users_is_not_moved_to_another_package() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
class Dog {
}
//- /app/Main.java
package app;
class Main {
    Dog dog;
}
"#,
    );
    let position = at(&fx, "class Dog");
    let error =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("package", "app.text"))
            .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("package-private") || m.contains("包")),
        "{error:?}"
    );
}

#[test]
fn static_erasure_clash_is_refused() {
    let fx = fixture(
        r#"
//- /a/Source.java
package a;
import java.util.List;
public class Source {
    public static int util(List<String> xs) { return 1; }
}
//- /b/Target.java
package b;
import java.util.List;
public class Target {
    public static int util(List<Integer> xs) { return 2; }
}
"#,
    );
    let position = at(&fx, "util(List<String>");
    let error = crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "b.Target"))
        .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("already") || m.contains("声明")),
        "{error:?}"
    );
}

#[test]
fn new_file_using_private_outer_member_is_refused() {
    let fx = fixture(
        r#"
package app;
class Outer {
    private static int secret;
    static class Inner {
        int get() { return secret; }
    }
}
"#,
    );
    let position = at(&fx, "class Inner");
    let error = crate::move_refactoring::move_edit(&fx.db, position, &choice("newFile", "newFile"))
        .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("accessible") || m.contains("访问")),
        "{error:?}"
    );
}

#[test]
fn instance_method_inherited_members_follow_the_origin() {
    let fx = fixture(
        r#"
class Base {
    int baseValue;
    static int helper() { return 1; }
    int baseMethod() { return 2; }
}
class A extends Base {
    int m(B b) { return helper() + baseValue + baseMethod() + b.other(); }
}
class B {
    int other() { return 3; }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let (change, warnings) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:b"))
            .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("Base.helper()"), "{main}");
    assert!(main.contains("a.baseValue"), "{main}");
    assert!(main.contains("a.baseMethod()"), "{main}");
}

#[test]
fn overriding_instance_method_is_refused() {
    let fx = fixture(
        r#"
class A {
    int m(B b) { return b.other(); }
}
class C extends A {
    int m(B b) { return 9; }
}
class B {
    int other() { return 2; }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let error =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:b"))
            .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("覆写") || m.contains("dispatch")),
        "{error:?}"
    );
}

#[test]
fn inaccessible_destination_is_refused() {
    let fx = fixture(
        r#"
//- /a/Source.java
package a;
public class Source {
    public static int util() { return 1; }
}
//- /b/Target.java
package b;
class Target {
}
//- /c/Main.java
package c;
class Main {
    int run() { return a.Source.util(); }
}
"#,
    );
    let position = at(&fx, "util()");
    let error = crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "b.Target"))
        .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("accessible") || m.contains("访问")),
        "{error:?}"
    );
}

#[test]
fn text_block_indentation_survives_a_move() {
    let fx = fixture(
        r#"
class Source {
    static String s() {
        return """
 x
    """;
    }
}
class Target {
}
"#,
    );
    let position = at(&fx, " s() {");
    let (change, _) =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("class", "Target")).unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(
        main.lines().any(|line| line == "     x"),
        "text block line lost its leading space:\n{main}"
    );
}

#[test]
fn recursive_instance_method_is_refused() {
    let fx = fixture(
        r#"
class A {
    int m(B b) { return m(b); }
}
class B {
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let error =
        crate::move_refactoring::move_edit(&fx.db, position, &choice("parameter", "parameter:b"))
            .unwrap_err();
    assert!(
        error
            .iter()
            .any(|message| message.contains("ecursive") || message.contains("递归")),
        "{error:?}"
    );
}
