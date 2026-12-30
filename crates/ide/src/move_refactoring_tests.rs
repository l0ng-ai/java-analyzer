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

fn at_in(fx: &test_fixture::Fixture, path: &str, needle: &str) -> crate::FilePosition {
    let file = fx.files.iter().find(|file| file.path == path).unwrap();
    let text = file.source.text(&fx.db).to_string();
    let found = text.find(needle).unwrap();
    crate::FilePosition {
        file_id: file.file_id,
        offset: syntax::TextSize::from((found + 1) as u32),
    }
}

fn choice(kind: &str, id: &str) -> crate::MoveChoice {
    crate::MoveChoice {
        kind: kind.to_owned(),
        id: id.to_owned(),
        name: String::new(),
    }
}

fn named_choice(kind: &str, id: &str, name: &str) -> crate::MoveChoice {
    crate::MoveChoice {
        kind: kind.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
    }
}

/// Moves the instance method at `needle` to a field or parameter and applies the edit. Nothing
/// may be left for the user to update by hand.
fn instance_move(fx: &test_fixture::Fixture, needle: &str, kind: &str, id: &str) -> Applied {
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at(fx, needle),
        &choice(kind, id),
        crate::MoveKind::InstanceMethod,
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    apply(fx, &change)
}

fn instance_move_error(
    fx: &test_fixture::Fixture,
    needle: &str,
    kind: &str,
    id: &str,
) -> Vec<String> {
    crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at(fx, needle),
        &choice(kind, id),
        crate::MoveKind::InstanceMethod,
    )
    .unwrap_err()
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
    assert!(!info.top_level, "{info:?}");
    assert!(info.destinations.is_empty(), "{info:?}");
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    )
    .unwrap();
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
fn static_member_move_adds_target_import_only_for_a_rewritten_qualifier() {
    let fx = fixture(
        r#"
//- /a/Source.java
package a;
public class Source {
    public static int value(int n) { return n * 2; }
    public static int FIELD = 7;
}
//- /b/Target.java
package b;
public class Target {}
//- /c/StaticOnly.java
package c;
import static a.Source.value;
class StaticOnly { int f() { return value(3); } }
//- /c/Mixed.java
package c;
import static a.Source.value;
import a.Source;
class Mixed { int f() { return value(3) + Source.value(4); } }
//- /c/Wildcard.java
package c;
import static a.Source.*;
class Wildcard { int f() { return value(3) + FIELD; } }
//- /c/FieldOnly.java
package c;
import static a.Source.FIELD;
class FieldOnly { int f() { return FIELD; } }
"#,
    );

    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Source.java", "value(int"),
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let only = text(&applied, "/c/StaticOnly.java");
    assert!(only.contains("import static b.Target.value;"), "{only}");
    assert!(only.contains("return value(3);"), "{only}");
    assert!(!only.contains("import b.Target;"), "{only}");
    let mixed = text(&applied, "/c/Mixed.java");
    assert!(mixed.contains("import b.Target;"), "{mixed}");
    assert!(
        mixed.contains("return value(3) + Target.value(4);"),
        "{mixed}"
    );
    let wildcard = text(&applied, "/c/Wildcard.java");
    assert!(wildcard.contains("import static a.Source.*;"), "{wildcard}");
    assert!(wildcard.contains("import b.Target;"), "{wildcard}");
    assert!(
        wildcard.contains("return Target.value(3) + FIELD;"),
        "{wildcard}"
    );

    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Source.java", "FIELD ="),
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let field = text(&applied, "/c/FieldOnly.java");
    assert!(field.contains("import static b.Target.FIELD;"), "{field}");
    assert!(field.contains("return FIELD;"), "{field}");
    assert!(!field.contains("import b.Target;"), "{field}");
}

#[test]
fn static_member_move_preserves_overload_import_and_qualifies_moved_call() {
    let fx = fixture(
        r#"
//- /a/Source.java
package a;
public class Source {
    public static int value(int n) { return n * 2; }
    public static int value(String s) { return s.length(); }
}
//- /b/Target.java
package b;
public class Target {}
//- /c/Use.java
package c;
import static a.Source.value;
class Use { int f() { return value(3) + value("hi"); } }
"#,
    );
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Source.java", "value(int"),
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let user = text(&applied, "/c/Use.java");
    assert!(user.contains("import static a.Source.value;"), "{user}");
    assert!(user.contains("import b.Target;"), "{user}");
    assert!(
        user.contains("return Target.value(3) + value(\"hi\");"),
        "{user}"
    );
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
    assert!(!info.top_level, "{info:?}");
    assert_eq!(info.destinations.len(), 1, "{info:?}");
    assert_eq!(info.destinations[0].kind, "newFile");
    assert_eq!(info.destinations[0].name, "Inner");
    assert!(
        info.destinations
            .iter()
            .all(|d| d.kind != "class" && d.kind != "package"),
        "{info:?}"
    );
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("class Target"), "{main}");
    assert_eq!(main.matches("class Inner").count(), 1, "{main}");
    assert!(main.contains("Target.Inner make()"), "{main}");
    assert!(main.contains("new Target.Inner()"), "{main}");
}

#[test]
fn moving_nested_type_into_unnamed_package_uses_qualified_references_without_imports() {
    let fx = fixture(
        r#"
//- /Outer.java
class Outer {
    static class Inner {
        static int value() { return 7; }
    }
    Inner make() { return new Inner(); }
}
//- /Target.java
class Target {
}
//- /Use.java
class Use {
    Outer.Inner value = new Outer.Inner();
    int read() { return Outer.Inner.value(); }
    Class<?> type() { return Outer.Inner.class; }
}
"#,
    );
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at(&fx, "class Inner"),
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let outer = text(&applied, "/Outer.java");
    let user = text(&applied, "/Use.java");
    let target = text(&applied, "/Target.java");
    assert!(
        !outer.contains("import ") && !user.contains("import "),
        "{outer} / {user}"
    );
    assert!(outer.contains("Target.Inner make()"), "{outer}");
    assert!(
        user.contains("Target.Inner value = new Target.Inner()"),
        "{user}"
    );
    assert!(user.contains("Target.Inner.value()"), "{user}");
    assert!(user.contains("Target.Inner.class"), "{user}");
    assert!(target.contains("static class Inner"), "{target}");
}

#[test]
fn moving_nested_type_into_unnamed_package_rejects_named_package_users() {
    let fx = fixture(
        r#"
//- /src/p/Outer.java
package p;
public class Outer { public static class Inner {} }
//- /src/Target.java
public class Target {}
//- /src/p/Use.java
package p;
class Use { Outer.Inner value = new Outer.Inner(); }
"#,
    );
    assert!(crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at(&fx, "class Inner"),
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .is_err());
}

#[test]
fn moving_nested_type_into_unnamed_package_removes_a_former_named_import() {
    let fx = fixture(
        r#"
//- /p/Outer.java
package p;
public class Outer { public static class Inner {} }
//- /Target.java
public class Target {}
//- /Use.java
import p.Outer.Inner;
class Use { Inner value = new Inner(); }
"#,
    );
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at(&fx, "class Inner"),
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let applied = apply(&fx, &change);
    let user = text(&applied, "/Use.java");
    assert!(!user.contains("import "), "{user}");
    assert!(
        user.contains("Target.Inner value = new Target.Inner()"),
        "{user}"
    );
}

#[test]
fn moving_nested_type_into_unnamed_package_rejects_member_imports() {
    for import in [
        "import static p.Outer.Inner.VALUE;",
        "import static p.Outer.Inner.*;",
        "import p.Outer.Inner.*;",
        "import p.Outer.Inner.Member;",
    ] {
        let fx = fixture(&format!(
            r#"
//- /p/Outer.java
package p;
public class Outer {{
    public static class Inner {{
        public static final int VALUE = 7;
        public static class Member {{}}
    }}
}}
//- /Target.java
public class Target {{}}
//- /Use.java
{import}
class Use {{}}
"#
        ));
        assert!(
            crate::move_refactoring::move_edit(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "class Inner"),
                &choice("class", "Target"),
                crate::MoveKind::Type,
            )
            .is_err(),
            "unsafe import: {import}"
        );
    }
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Inner"),
        crate::MoveKind::Type,
    )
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
    public int bark() { return 1; }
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
    assert!(info.top_level, "{info:?}");
    assert!(info.destinations.is_empty(), "{info:?}");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("package", "app.text"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    assert_eq!(applied.renames, vec!["text/Dog.java".to_owned()]);
    let dog = text(&applied, "/app/Dog.java");
    assert!(dog.contains("package app.text;"), "{dog}");
    let main = text(&applied, "/app/Main.java");
    assert!(main.contains("import app.text.Dog;"), "{main}");
}

#[test]
fn imports_replace_the_package_declaration_on_a_move_to_the_default_package() {
    let others = "//- /app/B.java\npackage app;\npublic class B {}\n\
        //- /app/B2.java\npackage app;\npublic class B2 {}\n\
        //- /app/Mark.java\npackage app;\npublic @interface Mark { Class<?> value(); }\n\
        //- /app/Hidden.java\npackage app;\n@interface Hidden {}\n";
    for (source, expected) in [
        (
            "package app;\r\n\r\nclass Cat { B2 b2; B b; }\r\n",
            "import app.B;\r\nimport app.B2;\r\n\r\nclass Cat { B2 b2; B b; }\r\n",
        ),
        (
            "/* l */\npackage app; // c\nclass Cat { B b; }\n",
            "/* l */\nimport app.B; // c\nclass Cat { B b; }\n",
        ),
        (
            "package app;\n\nimport java.util.List;\n\nclass Cat { List<B> list; }\n",
            "import app.B;\nimport java.util.List;\n\nclass Cat { List<B> list; }\n",
        ),
        (
            "@Mark(B.class) package app;\n\nclass Cat { Object b = new B(); }\n",
            "import app.B;\n\nclass Cat { Object b = new B(); }\n",
        ),
        // 只有被删掉的声明用到的类不需要 import
        ("@Hidden package app;\n\nclass Cat {}\n", "class Cat {}\n"),
    ] {
        let fx = fixture(&format!("{others}//- /app/Cat.java\n{source}"));
        let cat = fx.file_by_path("/app/Cat.java").file_id;
        let change =
            crate::move_class::move_files(&fx.db, crate::WindowScope::All, &[(cat, String::new())]);
        let mut edits = change.edits[0].1.clone();
        edits.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
        assert!(
            edits
                .windows(2)
                .all(|pair| pair[0].range.end() <= pair[1].range.start()),
            "{source:?}: {edits:?}"
        );
        assert_eq!(text(&apply(&fx, &change), "/app/Cat.java"), expected);
    }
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("static class Inner"), "{main}");
}

#[test]
fn public_nested_type_gets_one_public_static() {
    let fx = fixture(
        r#"
class Outer {
    public static class Inner {
    }
}
class Target {
}
"#,
    );
    let position = at(&fx, "class Inner");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("public static class Inner"), "{main}");
    assert!(!main.contains("public public"), "{main}");
    assert!(!main.contains("static public"), "{main}");
}

#[test]
fn public_top_level_type_gets_one_public_static_when_moved_into_a_class() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /app/Target.java
package app;
public class Target {
}
"#,
    );
    let position = at_in(&fx, "/app/Dog.java", "class Dog");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "app.Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let target = text(&applied, "/app/Target.java");
    assert!(target.contains("public static class Dog"), "{target}");
    assert!(!target.contains("public public"), "{target}");
    assert!(!target.contains("static public"), "{target}");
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "b.Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/q/Main.java");
    assert!(main.contains("import static b.Target.Inner.f;"), "{main}");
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "c.Target"),
        crate::MoveKind::StaticMember,
    )
    .unwrap();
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Inner"),
        crate::MoveKind::Type,
    )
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("package", "app.text"),
        crate::MoveKind::Type,
    )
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("package", "app.text"),
        crate::MoveKind::Type,
    )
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("package", "app.text"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("package-private") || m.contains("包")),
        "{error:?}"
    );
}

#[test]
fn package_move_rejects_access_to_members_left_in_old_package() {
    for (subject, helper) in [
        ("public class Subject { int run() { return Helper.value(); } }", "class Helper { public static int value() { return 7; } }"),
        ("public class Subject { int run() { return Helper.value(); } }", "public class Helper { static int value() { return 7; } }"),
        ("public class Subject { int run() { return Helper.value; } }", "public class Helper { static int value = 7; }"),
        ("public class Subject { Helper run() { return new Helper(); } }", "public class Helper { Helper() {} }"),
        ("public class Subject extends Helper {}", "public class Helper { Helper() {} }"),
        ("public class Subject extends Helper { @Override int value() { return 2; } }", "public class Helper { int value() { return 1; } }"),
        ("public class Subject extends Helper { int value() { return 2; } }", "public class Helper { int value() { return 1; } }"),
        ("public class Subject extends Helper { Subject() { super(7); } }", "public class Helper { Helper(int n) {} }"),
        ("public class Subject { java.util.function.Supplier<Helper> run() { return Helper::new; } }", "public class Helper { Helper() {} }"),
    ] {
        let fx = fixture(&format!("//- /a/Subject.java\npackage a;\n{subject}\n//- /a/Helper.java\npackage a;\n{helper}\n//- /b/Anchor.java\npackage b; public class Anchor {{}}\n"));
        let err = crate::move_refactoring::move_edit(&fx.db, crate::WindowScope::All, at(&fx, "class Subject"), &choice("package", "b"), crate::MoveKind::Type);
        assert!(err.is_err(), "unsafe outgoing access: {subject}");
    }
}

#[test]
fn package_move_rejects_incoming_package_access_without_blocking_public_members() {
    for (subject, user, safe) in [
        (
            "public class Subject { Subject() {} }",
            "class User { Subject value = new Subject(); }",
            false,
        ),
        (
            "public class Subject { static int value() { return 7; } }",
            "class User { int value = Subject.value(); }",
            false,
        ),
        (
            "public class Subject { int value() { return 7; } }",
            "class User { int value(Subject x) { return x.value(); } }",
            false,
        ),
        (
            "public class Subject { int value = 7; }",
            "class User { int value(Subject x) { return x.value; } }",
            false,
        ),
        (
            "public class Subject { Subject() {} }",
            "class User extends Subject {}",
            false,
        ),
        (
            "public class Subject { int value() { return 1; } }",
            "class User extends Subject { @Override int value() { return 2; } }",
            false,
        ),
        (
            "public class Subject { int value() { return 1; } }",
            "class User extends Subject { int value() { return 2; } }",
            false,
        ),
        (
            "public class Subject { public int value() { return 1; } }",
            "class User extends Subject { @Override public int value() { return 2; } }",
            true,
        ),
        (
            "public class Subject { Subject(int n) {} }",
            "class User extends Subject { User() { super(7); } }",
            false,
        ),
        (
            "public class Subject { Subject() {} }",
            "class User { java.util.function.Supplier<Subject> s = Subject::new; }",
            false,
        ),
        (
            "public class Subject { public Subject() {} public static int value() { return 7; } }",
            "class User { int value = Subject.value(); Subject s = new Subject(); }",
            true,
        ),
        (
            "public interface Subject { int VALUE = 7; int value(); }",
            "class User { int call(Subject x) { return x.value() + Subject.VALUE; } }",
            true,
        ),
        (
            "public class Subject { protected int value() { return 7; } }",
            "class User extends Subject { int call() { return value(); } }",
            true,
        ),
    ] {
        let fx = fixture(&format!("//- /a/Subject.java\npackage a;\n{subject}\n//- /a/User.java\npackage a;\n{user}\n//- /b/Anchor.java\npackage b; public class Anchor {{}}\n"));
        let needle = if subject.contains("interface") {
            "interface Subject"
        } else {
            "class Subject"
        };
        let res = crate::move_refactoring::move_edit(
            &fx.db,
            crate::WindowScope::All,
            at(&fx, needle),
            &choice("package", "b"),
            crate::MoveKind::Type,
        );
        assert_eq!(res.is_ok(), safe, "incoming {subject} / {user}");
    }
}

#[test]
fn package_move_preserves_explicit_public_constructor_and_interface_class_access() {
    for (subject, other) in [
        (
            "public class Subject extends Helper { Subject() { super(7); } }",
            "public class Helper { Helper() {} public Helper(int n) {} }",
        ),
        (
            "public class Subject { Subject() {} public Subject(int n) {} }",
            "class Helper extends Subject { Helper() { super(7); } }",
        ),
        (
            "public interface Subject { class Nested {} }",
            "class Helper { Subject.Nested field; }",
        ),
        (
            "public class Subject { Helper.Nested field; }",
            "public interface Helper { class Nested {} }",
        ),
    ] {
        let fx = fixture(&format!("//- /a/Subject.java\npackage a;\n{subject}\n//- /a/Helper.java\npackage a;\n{other}\n//- /b/Anchor.java\npackage b; public class Anchor {{}}\n"));
        let needle = if subject.contains("interface") {
            "interface Subject"
        } else {
            "class Subject"
        };
        let res = crate::move_refactoring::move_edit(
            &fx.db,
            crate::WindowScope::All,
            at(&fx, needle),
            &choice("package", "b"),
            crate::MoveKind::Type,
        );
        assert!(
            res.is_ok(),
            "safe package move was refused: {subject} / {other}: {res:?}"
        );
    }
}

#[test]
fn package_move_preserves_public_members_inherited_from_package_private_class() {
    let fx = fixture(
        r#"
//- /a/Base.java
package a;
class Base { public int value() { return 7; } public static int FIELD = 8; public static class Nested {} }
//- /a/Public.java
package a;
public class Public extends Base {}
//- /a/Subject.java
package a;
public class Subject { int f(Public p) { return p.value() + Public.FIELD; } Public.Nested n; }
//- /b/Anchor.java
package b;
public class Anchor {}
"#,
    );
    let res = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at(&fx, "class Subject"),
        &choice("package", "b"),
        crate::MoveKind::Type,
    );
    assert!(
        res.is_ok(),
        "public inheritance remains accessible through subclass: {res:?}"
    );
}

#[test]
fn package_move_keeps_package_access_when_both_files_move_together() {
    let fx = fixture(
        r#"
//- /a/Subject.java
package a;
public class Subject { int n = Helper.value(); }
//- /a/Helper.java
package a;
class Helper { static int value() { return 7; } }
//- /b/Anchor.java
package b;
public class Anchor {}
"#,
    );
    let subject = fx.file_by_path("/a/Subject.java").file_id;
    let helper = fx.file_by_path("/a/Helper.java").file_id;
    assert!(crate::move_class::move_files_checked(
        &fx.db,
        crate::WindowScope::All,
        &[(subject, "b".into()), (helper, "b".into())]
    )
    .is_ok());
}

#[test]
fn package_move_preserves_protected_access_only_when_valid_across_packages() {
    let helper = "public class Helper {
        protected int field = 7;
        protected int value() { return 8; }
        protected static int count = 9;
        protected static int stat() { return 10; }
        protected Helper() {}
        protected static class Nested {}
    }";
    for (subject, safe) in [
        ("public class Subject { int f(Helper h) { return h.field; } }", false),
        ("public class Subject { int f(Helper h) { return h.value(); } }", false),
        ("public class Subject { int f() { return Helper.count + Helper.stat(); } }", false),
        ("public class Subject { Helper.Nested n; }", false),
        ("public class Subject { Helper f() { return new Helper(); } }", false),
        ("public class Subject extends Helper { Helper f() { return new Helper(); } }", false),
        ("public class Subject { java.util.function.Supplier<Helper> f() { return Helper::new; } }", false),
        ("public class Subject { Helper f() { return new Helper() {}; } }", true),
        ("public class Subject extends Helper { Subject() { super(); } }", true),
        ("public class Subject extends Helper {}", true),
        ("public class Subject extends Helper { int f(Helper h) { return h.field + h.value(); } }", false),
        ("public class Subject extends Helper { int f(Subject s) { return s.field + s.value() + this.field + super.value() + field + value(); } }", true),
        ("public class Subject extends Helper { int f() { return Helper.count + Helper.stat() + count + stat(); } }", true),
        ("public class Subject extends Helper { Helper.Nested n; }", true),
        ("public class Subject extends Helper { class Inner { int f(Subject s) { return field + s.value() + Subject.this.field; } } }", true),
        ("public class Subject extends Helper { class Inner { int f(Helper h) { return h.field; } } }", false),
        ("public class Subject extends Helper { java.util.function.ToIntFunction<Helper> f() { return Helper::value; } }", false),
        ("public class Subject extends Helper { java.util.function.ToIntFunction<Subject> f() { return Helper::value; } }", false),
        ("public class Subject extends Helper { java.util.function.ToIntFunction<Helper> f() { return a.Helper::value; } }", false),
        ("public class Subject extends Helper { java.util.function.ToIntFunction<Subject> f() { return Subject::value; } }", true),
        ("public class Subject extends Helper { java.util.function.IntSupplier f(Helper h) { return h::value; } }", false),
        ("public class Subject extends Helper { java.util.function.IntSupplier f(Subject s) { return s::value; } }", true),
        ("import static a.Helper.stat; public class Subject extends Helper { int f() { return stat(); } }", false),
        ("public class Subject extends Helper { <T extends Subject> int f(T s) { return s.field; } }", true),
        ("public class Subject extends Helper { <T extends Helper> int f(T s) { return s.field; } }", false),
    ] {
        let fx = fixture(&format!("//- /a/Subject.java\npackage a;\n{subject}\n//- /a/Helper.java\npackage a;\n{helper}\n//- /b/Anchor.java\npackage b; public class Anchor {{}}\n"));
        let result = crate::move_class::move_to_package_checked(
            &fx.db, crate::WindowScope::All, fx.file_by_path("/a/Subject.java").file_id, "b",
        );
        assert_eq!(result.is_ok(), safe, "{subject}: {result:?}");
    }
}

#[test]
fn package_move_checks_incoming_protected_access_and_preserves_public_overloads() {
    for (subject, helper, safe) in [
        ("public class Subject { protected int value() { return 7; } }",
         "public class Helper { int f(Subject s) { return s.value(); } }", false),
        ("public class Subject { protected int value() { return 7; } }",
         "public class Helper extends Subject { int f(Helper h) { return h.value() + super.value(); } }", true),
        ("public class Subject { int f(Helper h) { return h.value(7); } }",
         "public class Helper { protected int value() { return 0; } public int value(int n) { return n; } }", true),
    ] {
        let fx = fixture(&format!("//- /a/Subject.java\npackage a;\n{subject}\n//- /a/Helper.java\npackage a;\n{helper}\n//- /b/Anchor.java\npackage b; public class Anchor {{}}\n"));
        let result = crate::move_class::move_to_package_checked(
            &fx.db, crate::WindowScope::All, fx.file_by_path("/a/Subject.java").file_id, "b",
        );
        assert_eq!(result.is_ok(), safe, "{subject}: {result:?}");
        let moves = [
            (fx.file_by_path("/a/Subject.java").file_id, "b".to_owned()),
            (fx.file_by_path("/a/Helper.java").file_id, "b".to_owned()),
        ];
        assert!(crate::move_class::move_files_checked(&fx.db, crate::WindowScope::All, &moves).is_ok());
    }
}

#[test]
fn package_move_method_reference_keeps_the_public_overload() {
    let fx = fixture(
        r#"
//- /a/Helper.java
package a;
public class Helper {
    protected int value() { return 0; }
    public int value(int n) { return n; }
}
//- /a/Subject.java
package a;
public class Subject extends Helper {
    public interface Fn { int apply(Helper h, int n); }
    Fn f() { return Helper::value; }
}
//- /b/Anchor.java
package b;
public class Anchor {}
"#,
    );
    assert!(crate::move_class::move_to_package_checked(
        &fx.db,
        crate::WindowScope::All,
        fx.file_by_path("/a/Subject.java").file_id,
        "b"
    )
    .is_ok());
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    )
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Inner"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("accessible") || m.contains("访问")),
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    )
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "Target"),
        crate::MoveKind::StaticMember,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(
        main.lines().any(|line| line == "     x"),
        "text block line lost its leading space:\n{main}"
    );
}

#[test]
fn kind_mismatch_is_refused() {
    let fx = fixture(
        r#"
class Outer {
    static class Inner {
    }
}
"#,
    );
    let position = at(&fx, "class Inner");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("newFile", "newFile"),
        crate::MoveKind::StaticMember,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("no longer") || m.contains("不再是")),
        "{error:?}"
    );
}

#[test]
fn new_file_rejects_invalid_identifier() {
    let fx = fixture(
        r#"
class Outer {
    static class Inner {
    }
}
"#,
    );
    let position = at(&fx, "class Inner");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "bad-name"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("valid Java identifier") || m.contains("合法")),
        "{error:?}"
    );
}

#[test]
fn new_file_colliding_with_an_existing_file_is_refused() {
    let fx = fixture(
        r#"
//- /app/Inner.java
package app;
class Other {
}
//- /app/Outer.java
package app;
class Outer {
    static class Inner {
    }
}
"#,
    );
    let position = at_in(&fx, "/app/Outer.java", "class Inner");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Inner"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("already") || m.contains("已")),
        "{error:?}"
    );
}

#[test]
fn new_file_with_a_different_name_keeps_the_type_package_private() {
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Renamed"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    assert_eq!(applied.creates.len(), 1);
    let (name, content) = &applied.creates[0];
    assert_eq!(name, "Renamed.java");
    assert!(content.contains("class Inner"), "{content}");
    assert!(!content.contains("public"), "{content}");
}

#[test]
fn new_file_with_a_different_name_for_a_public_type_is_refused() {
    let fx = fixture(
        r#"
//- /app/Outer.java
package app;
class Outer {
    public static class Inner {
    }
}
"#,
    );
    let position = at_in(&fx, "/app/Outer.java", "class Inner");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Renamed"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("public") || m.contains("公开")),
        "{error:?}"
    );
}

#[test]
fn class_destination_by_qualified_name_finds_a_nested_class() {
    let fx = fixture(
        r#"
//- /app/Outer.java
package app;
public class Outer {
    public static class Inner {
    }
}
//- /app/Host.java
package app;
public class Host {
    public static class Container {
    }
}
"#,
    );
    let position = at_in(&fx, "/app/Outer.java", "class Inner");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "app.Host.Container"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let target = text(&applied, "/app/Host.java");
    assert!(target.contains("class Inner"), "{target}");
    let outer = text(&applied, "/app/Outer.java");
    assert!(!outer.contains("class Inner"), "{outer}");
}

#[test]
fn moving_a_type_into_itself_or_descendant_is_refused() {
    let fx = fixture(
        r#"
class Outer {
    static class Inner {
    }
}
"#,
    );
    let position = at(&fx, "class Outer");
    for id in ["Outer", "Outer.Inner"] {
        let error = crate::move_refactoring::move_edit(
            &fx.db,
            crate::WindowScope::All,
            position,
            &choice("class", id),
            crate::MoveKind::Type,
        )
        .unwrap_err();
        assert!(
            error
                .iter()
                .any(|m| m.contains("itself") || m.contains("自己")),
            "{error:?}"
        );
    }
}

#[test]
fn sole_top_level_type_moves_into_another_class() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
    int bark() { return 1; }
}
//- /app/Target.java
package app;
public class Target {
}
"#,
    );
    let position = at_in(&fx, "/app/Dog.java", "class Dog");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert!(info.top_level, "{info:?}");
    assert!(info.destinations.is_empty(), "{info:?}");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "app.Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let target = text(&applied, "/app/Target.java");
    assert!(target.contains("class Dog"), "{target}");
    let dog = text(&applied, "/app/Dog.java");
    assert!(!dog.contains("class Dog"), "{dog}");
}

#[test]
fn move_type_rewrites_nested_generic_references_without_overlapping_edits() {
    let fx = fixture(
        r#"
//- /a/Outer.java
package a;
public class Outer<T> {}
//- /b/Target.java
package b;
public class Target {}
//- /c/Use.java
package c;
public class Use { a.Outer<a.Outer<String>> value; }
"#,
    );
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Outer.java", "class Outer"),
        &choice("class", "b.Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    assert!(warnings.is_empty());
    let applied = apply(&fx, &change);
    let use_text = text(&applied, "/c/Use.java");
    assert!(use_text.contains("Outer<Outer<String>>"), "{use_text}");
    assert!(!use_text.contains("a.Outer"), "{use_text}");
}

#[test]
fn move_with_conflicting_qualified_recursive_reference_is_refused() {
    let fx = fixture(
        r#"
//- /a/Outer.java
package a;
public class Outer {
    public static int fact(int n) { return n == 0 ? 1 : Outer.fact(n - 1); }
}
//- /b/Target.java
package b;
public class Target {}
//- /c/Use.java
package c;
public class Use { int value = a.Outer.fact(3); }
"#,
    );
    let result = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Outer.java", "fact(int"),
        &choice("class", "b.Target"),
        crate::MoveKind::StaticMember,
    );
    assert!(
        result.is_err(),
        "Move must not return a partial edit: {result:?}"
    );
}

#[test]
fn nested_type_moved_to_a_new_file_imports_the_new_top_level_name() {
    let fx = fixture(
        r#"
//- /app/Outer.java
package app;
public class Outer {
    public static class Inner {
    }
}
//- /app/Same.java
package app;
class Same {
    Outer.Inner inner;
}
//- /c/User.java
package c;
import app.Outer;
class User {
    Outer.Inner inner;
}
"#,
    );
    let position = at_in(&fx, "/app/Outer.java", "class Inner");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Inner"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    assert_eq!(applied.creates.len(), 1);
    let (name, content) = &applied.creates[0];
    assert_eq!(name, "Inner.java");
    assert!(content.contains("class Inner"), "{content}");
    let same = text(&applied, "/app/Same.java");
    assert!(same.contains("Inner inner"), "{same}");
    assert!(!same.contains("Outer.Inner"), "{same}");
    assert!(!same.contains("import app.Inner;"), "{same}");
    let user = text(&applied, "/c/User.java");
    assert!(user.contains("import app.Inner;"), "{user}");
    assert!(user.contains("Inner inner"), "{user}");
    assert!(!user.contains("Outer.Inner"), "{user}");
    for (_, text) in applied.files.iter().chain(&applied.creates) {
        assert!(
            !text.contains("import app.Outer.Inner;"),
            "stale nested import:\n{text}"
        );
    }
}

#[test]
fn nested_type_moved_to_a_new_file_imports_sibling_nested_types() {
    let fx = fixture(
        r#"
//- /app/Tree.java
package app;
class Tree {
    enum Color { RED }
    static class Node {
        Color c;
    }
}
"#,
    );
    let position = at_in(&fx, "/app/Tree.java", "class Node");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Node"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let (name, content) = &applied.creates[0];
    assert_eq!(name, "Node.java");
    assert!(content.contains("import app.Tree.Color;"), "{content}");
    assert!(content.contains("Color c;"), "{content}");
}

#[test]
fn secondary_top_level_type_is_not_top_level_and_cannot_move_to_a_package() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
class Extra {
}
"#,
    );
    let extra = at_in(&fx, "/app/Dog.java", "class Extra");
    let info = crate::move_refactoring::move_info(&fx.db, extra).unwrap();
    assert!(!info.top_level, "{info:?}");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        extra,
        &choice("package", "other"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|message| message.contains("top-level") || message.contains("顶层")),
        "{error:?}"
    );

    let dog = at_in(&fx, "/app/Dog.java", "class Dog");
    let info = crate::move_refactoring::move_info(&fx.db, dog).unwrap();
    assert!(info.top_level, "{info:?}");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        dog,
        &choice("package", "other"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    assert!(text(&applied, "/app/Dog.java").contains("package other;"));
}

#[test]
fn library_source_types_and_members_are_not_movable() {
    use base_db::{salsa::Setter, workspace, FileEntry, FileKind};
    use std::sync::Arc;

    let mut fx = fixture(
        r#"
//- /app/Lib.java
package app;
public class Lib {
    public static int util() {
        return 1;
    }
}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    let file = fx.file_by_path("/app/Lib.java").clone();
    files.insert(
        file.file_id,
        FileEntry {
            source: file.source,
            kind: FileKind::Library { container: None },
        },
    );
    ws.set_files(&mut fx.db).to(Arc::new(files));

    let type_position = at_in(&fx, "/app/Lib.java", "class Lib");
    assert!(
        crate::move_refactoring::move_info(&fx.db, type_position).is_none(),
        "a library type must not be movable"
    );
    assert!(
        crate::move_refactoring::move_edit(
            &fx.db,
            crate::WindowScope::All,
            type_position,
            &named_choice("newFile", "newFile", "Lib"),
            crate::MoveKind::Type,
        )
        .is_err(),
        "moving a library type must fail"
    );

    let member_position = at_in(&fx, "/app/Lib.java", "util()");
    assert!(
        crate::move_refactoring::move_info(&fx.db, member_position).is_none(),
        "a library member must not be movable"
    );
    assert!(
        crate::move_refactoring::move_edit(
            &fx.db,
            crate::WindowScope::All,
            member_position,
            &choice("class", "app.Lib"),
            crate::MoveKind::StaticMember,
        )
        .is_err(),
        "moving a library member must fail"
    );
}

#[test]
fn new_file_rejects_a_chosen_name_that_is_an_existing_type() {
    let fx = fixture(
        r#"
//- /app/Holder.java
package app;
class Renamed {
}
//- /app/Outer.java
package app;
class Outer {
    static class Inner {
    }
}
"#,
    );
    let position = at_in(&fx, "/app/Outer.java", "class Inner");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Renamed"),
        crate::MoveKind::Type,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("already") || m.contains("已")),
        "{error:?}"
    );
}

#[test]
fn nested_type_moved_to_a_new_file_rewrites_qualified_expressions() {
    let fx = fixture(
        r#"
//- /app/Tree.java
package app;
public class Tree {
    public enum Color { RED, BLACK }
}
//- /app/Same.java
package app;
class Same {
    Object first() { return Tree.Color.RED; }
}
//- /c/User.java
package c;
import app.Tree;
class User {
    Object all() { return Tree.Color.values(); }
}
"#,
    );
    let position = at_in(&fx, "/app/Tree.java", "enum Color");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &named_choice("newFile", "newFile", "Color"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let same = text(&applied, "/app/Same.java");
    assert!(same.contains("return Color.RED;"), "{same}");
    let user = text(&applied, "/c/User.java");
    assert!(user.contains("import app.Color;"), "{user}");
    assert!(user.contains("return Color.values();"), "{user}");
}

#[test]
fn type_moved_into_a_class_does_not_import_itself() {
    let fx = fixture(
        r#"
//- /app/Outer.java
package app;
public class Outer {
    public static class Inner {
        public static Inner create() { return new Inner(); }
    }
}
//- /app/Target.java
package app;
public class Target {
}
"#,
    );
    let position = at_in(&fx, "/app/Outer.java", "class Inner");
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("class", "app.Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let target = text(&applied, "/app/Target.java");
    assert!(target.contains("class Inner"), "{target}");
    assert!(!target.contains("import app.Outer.Inner;"), "{target}");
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
    assert!(!info.top_level, "{info:?}");
    let parameter = info
        .destinations
        .iter()
        .find(|d| d.kind == "parameter" && d.id == "parameter:b")
        .unwrap_or_else(|| panic!("{info:?}"));
    assert_eq!(parameter.name, "b");
    assert_eq!(parameter.target_type, "B");
    assert!(!parameter.is_field);
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::InstanceMethod,
    )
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
    let field = info
        .destinations
        .iter()
        .find(|d| d.kind == "field" && d.id == "field:target")
        .unwrap_or_else(|| panic!("{info:?}"));
    assert_eq!(field.name, "target");
    assert_eq!(field.target_type, "B");
    assert!(field.is_field);
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("field", "field:target"),
        crate::MoveKind::InstanceMethod,
    )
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
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::InstanceMethod,
    )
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::InstanceMethod,
    )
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
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:i"),
        crate::MoveKind::InstanceMethod,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let main = text(&applied, "/Main.java");
    assert!(main.contains("default"), "{main}");
    assert!(!main.contains("private int m"), "{main}");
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
    let (change, warnings) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::InstanceMethod,
    )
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::InstanceMethod,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("覆写") || m.contains("dispatch")),
        "{error:?}"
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
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::InstanceMethod,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|message| message.contains("ecursive") || message.contains("递归")),
        "{error:?}"
    );
}

#[test]
fn instance_method_info_has_only_local_destinations() {
    let fx = fixture(
        r#"
class A {
    B target = new B();
    int value;
    int m(B b, int n) { return value + b.other() + n; }
}
class B {
    int other() { return 2; }
}
"#,
    );
    let position = at(&fx, "int m(B b, int n)");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert_eq!(info.kind, crate::MoveKind::InstanceMethod);
    assert!(!info.top_level, "{info:?}");
    assert!(
        info.destinations
            .iter()
            .all(|d| d.kind == "field" || d.kind == "parameter"),
        "{info:?}"
    );
    assert_eq!(
        info.destinations
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>(),
        ["field:target", "parameter:b"]
    );
}

#[test]
fn instance_method_info_without_destinations_still_returns_some() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(int x) { return value + x; }
}
"#,
    );
    let position = at(&fx, "int m(int x)");
    let info = crate::move_refactoring::move_info(&fx.db, position).unwrap();
    assert_eq!(info.kind, crate::MoveKind::InstanceMethod);
    assert!(!info.top_level, "{info:?}");
    assert!(info.destinations.is_empty(), "{info:?}");
}

#[test]
fn instance_method_kind_mismatch_is_refused() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(B b) { return value + b.other(); }
}
class B {
    int other() { return 2; }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    let error = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        position,
        &choice("parameter", "parameter:b"),
        crate::MoveKind::StaticMember,
    )
    .unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("不再是") || m.contains("no longer")),
        "{error:?}"
    );
}

#[test]
fn instance_method_rejects_class_package_and_new_file_destinations() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(B b) { return value + b.other(); }
}
class B {
    int other() { return 2; }
}
"#,
    );
    let position = at(&fx, "int m(B b)");
    for destination in [
        choice("class", "B"),
        choice("package", "app"),
        choice("newFile", "newFile"),
    ] {
        let error = crate::move_refactoring::move_edit(
            &fx.db,
            crate::WindowScope::All,
            position,
            &destination,
            crate::MoveKind::InstanceMethod,
        )
        .unwrap_err();
        assert!(
            error
                .iter()
                .any(|m| m.contains("只能") || m.contains("only move to a field or parameter")),
            "{error:?}"
        );
    }
}

// Review findings on the instance-method move (PR #135).

#[test]
fn instance_method_stripped_field_is_qualified_when_a_variable_captures_its_name() {
    let fx = fixture(
        r#"
class A {
    int byParameter(B b, int count) { return b.count * 10 + count; }
    int byLocal(B b) { int count = 1; return b.count + count; }
    int byLambdaParameter(B b) { F f = (count) -> b.count + count; return f.get(0); }
    int unshadowed(B b) { return b.count; }
}
interface F {
    int get(int count);
}
class B {
    int count = 7;
}
"#,
    );
    let applied = instance_move(
        &fx,
        "int byParameter(B b, int count)",
        "parameter",
        "parameter:b",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int byParameter(int count) { return this.count * 10 + count; }"),
        "{main}"
    );
    let applied = instance_move(&fx, "int byLocal(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int byLocal() { int count = 1; return this.count + count; }"),
        "{main}"
    );
    let applied = instance_move(
        &fx,
        "int byLambdaParameter(B b)",
        "parameter",
        "parameter:b",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains(
            "int byLambdaParameter() { F f = (count) -> this.count + count; return f.get(0); }"
        ),
        "{main}"
    );
    let applied = instance_move(&fx, "int unshadowed(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int unshadowed() { return count; }"),
        "{main}"
    );
}

#[test]
fn instance_method_calls_in_anonymous_and_local_classes_pass_a_qualified_this() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(B b) { return value + b.v; }
    int call() {
        Runnable r = new Runnable() { public void run() { m(new B()); } };
        class Local { int go() { return m(new B()); } }
        return new Local().go();
    }
    int viaLambda() {
        Supplier<B> s = () -> new B();
        return m(s.get());
    }
    int plain() { return m(new B()); }
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(&fx, "int m(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("public void run() { new B().m(A.this); }"),
        "{main}"
    );
    assert!(
        main.contains("int go() { return new B().m(A.this); }"),
        "{main}"
    );
    assert!(main.contains("return s.get().m(this);"), "{main}");
    assert!(
        main.contains("int plain() { return new B().m(this); }"),
        "{main}"
    );
    assert!(
        main.contains("int m(A a) { return a.value + v; }"),
        "{main}"
    );
}

#[test]
fn instance_method_field_destination_names_a_qualified_this_in_a_nested_class() {
    let fx = fixture(
        r#"
class A {
    B target = new B();
    int value;
    int m() { return target.v + value; }
    int call() {
        Runnable r = new Runnable() { public void run() { m(); } };
        return 1;
    }
    int plain() { return m(); }
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(
        &fx,
        "int m() { return target.v + value; }",
        "field",
        "field:target",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int m(A a) { return v + a.value; }"),
        "{main}"
    );
    assert!(
        main.contains("public void run() { A.this.target.m(A.this); }"),
        "{main}"
    );
    assert!(
        main.contains("int plain() { return this.target.m(this); }"),
        "{main}"
    );
}

#[test]
fn instance_method_field_destination_does_not_shadow_a_call_site_local() {
    let fx = fixture(
        r#"
class A {
    B target = new B();
    int m() { return target.v + 1; }
    int call(B target) { return m(); }
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(
        &fx,
        "int m() { return target.v + 1; }",
        "field",
        "field:target",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int call(B target) { return this.target.m(); }"),
        "{main}"
    );
}

#[test]
fn instance_method_call_in_a_nested_class_of_a_subclass_qualifies_that_subclass() {
    let fx = fixture(
        r#"
class A {
    int value;
    int m(B b) { return value + b.v; }
}
class C extends A {
    class Inner {
        int go(B b) { return m(b); }
    }
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(&fx, "int m(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int go(B b) { return b.m(C.this); }"),
        "{main}"
    );
}

#[test]
fn instance_method_using_private_static_members_of_the_source_is_refused() {
    let fx = fixture(
        r#"
class A {
    private static final int K = 3;
    private static int helper() { return 1; }
    int m(B b) { return helper() + K + b.v; }
}
class B {
    int v;
}
"#,
    );
    let error = instance_move_error(&fx, "int m(B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("accessible") || m.contains("无法访问")),
        "{error:?}"
    );
}

#[test]
fn instance_method_using_package_private_static_members_across_packages_is_refused() {
    let fx = fixture(
        r#"
//- /p1/A.java
package p1;
public class A {
    static int helper() { return 1; }
    public int m(p2.B b) { return helper() + b.v; }
}
//- /p2/B.java
package p2;
public class B {
    public int v;
}
"#,
    );
    let error = instance_move_error(&fx, "public int m(p2.B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("accessible") || m.contains("无法访问")),
        "{error:?}"
    );
}

#[test]
fn instance_method_using_public_static_members_across_packages_qualifies_them() {
    let fx = fixture(
        r#"
//- /p1/A.java
package p1;
public class A {
    public static int helper() { return 1; }
    public int m(p2.B b) { return helper() + b.v; }
}
//- /p2/B.java
package p2;
public class B {
    public int v;
}
"#,
    );
    let applied = instance_move(&fx, "public int m(p2.B b)", "parameter", "parameter:b");
    let b = text(&applied, "/p2/B.java");
    assert!(b.contains("import p1.A;"), "{b}");
    assert!(b.contains("int m() { return A.helper() + v; }"), "{b}");
}

#[test]
fn instance_method_clashing_with_a_method_the_target_inherits_is_refused() {
    let fx = fixture(
        r#"
class Base {
    public int m() { return 1; }
}
class B extends Base {
    int v;
}
class A {
    int m(B b) { return b.v; }
}
"#,
    );
    let error = instance_move_error(&fx, "int m(B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("name and parameters") || m.contains("同名")),
        "{error:?}"
    );
}

#[test]
fn instance_method_that_would_override_an_object_method_is_refused() {
    let fx = fixture(
        r#"
class A {
    String toString(B b) { return "x"; }
}
class B {
}
"#,
    );
    let error = instance_move_error(&fx, "toString(B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("name and parameters") || m.contains("同名")),
        "{error:?}"
    );
}

#[test]
fn instance_method_clashing_with_a_generic_supertypes_method_is_refused() {
    let fx = fixture(
        r#"
interface Vis<T> {
    void visit(T t);
}
class B implements Vis<String> {
}
class A {
    void visit(B b, String s) { }
}
"#,
    );
    let error = instance_move_error(&fx, "void visit(B b, String s)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("name and parameters") || m.contains("同名")),
        "{error:?}"
    );
}

#[test]
fn instance_method_overriding_through_a_generic_interface_is_refused() {
    let fx = fixture(
        r#"
interface Visitor<T> {
    void visit(T t);
}
class A implements Visitor<B> {
    public void visit(B b) { }
}
class B {
}
"#,
    );
    let error = instance_move_error(&fx, "public void visit(B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("overriding") || m.contains("覆写")),
        "{error:?}"
    );
}

#[test]
fn instance_method_moved_to_an_interface_drops_protected_and_final() {
    let fx = fixture(
        r#"
class A {
    int value;
    protected final int m(I i) { return value; }
}
interface I {
}
class Main {
    int run(A a, I i) { return a.m(i); }
}
"#,
    );
    let applied = instance_move(
        &fx,
        "protected final int m(I i)",
        "parameter",
        "parameter:i",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("default public int m(A a) { return a.value; }"),
        "{main}"
    );
    assert!(!main.contains("protected"), "{main}");
    assert!(!main.contains("final"), "{main}");
    assert!(main.contains("return i.m(a);"), "{main}");
}

#[test]
fn instance_method_that_reassigns_the_destination_parameter_is_refused() {
    let fx = fixture(
        r#"
class A {
    int m(B b) { b = new B(); return b.v; }
}
class B {
    int v;
}
"#,
    );
    let error = instance_move_error(&fx, "int m(B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("assigned") || m.contains("赋值")),
        "{error:?}"
    );
}

#[test]
fn instance_method_reading_a_protected_member_across_packages_is_refused() {
    let fx = fixture(
        r#"
//- /p1/A.java
package p1;
public class A {
    protected int v;
    public int m(p2.B b) { return v + b.w; }
}
//- /p2/B.java
package p2;
public class B extends p1.A {
    public int w;
}
"#,
    );
    let error = instance_move_error(&fx, "public int m(p2.B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("accessible") || m.contains("无法访问")),
        "{error:?}"
    );
}

#[test]
fn instance_method_reading_a_public_member_across_packages_moves() {
    let fx = fixture(
        r#"
//- /p1/A.java
package p1;
public class A {
    public int v;
    public int m(p2.B b) { return v + b.w; }
}
//- /p2/B.java
package p2;
public class B extends p1.A {
    public int w;
}
"#,
    );
    let applied = instance_move(&fx, "public int m(p2.B b)", "parameter", "parameter:b");
    let b = text(&applied, "/p2/B.java");
    assert!(b.contains("int m(A a) { return a.v + w; }"), "{b}");
}

#[test]
fn instance_method_origin_name_avoids_fields_the_target_inherits() {
    let fx = fixture(
        r#"
class Base {
    int a;
}
class B extends Base {
    int v;
}
class A {
    int value;
    int m(B b) { return value + b.v + b.a; }
}
"#,
    );
    let applied = instance_move(&fx, "int m(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int m(A a2) { return a2.value + v + a; }"),
        "{main}"
    );
}

#[test]
fn instance_method_moves_to_a_private_field() {
    let fx = fixture(
        r#"
class A {
    private B target = new B();
    int value;
    int m() { return this.target.v + value; }
    int bare() { Object locked = target; return value + locked.hashCode(); }
}
class B {
    int v;
}
class Main {
    int run(A a) { return a.m(); }
}
"#,
    );
    let applied = instance_move(
        &fx,
        "int m() { return this.target.v + value; }",
        "field",
        "field:target",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int m(A a) { return v + a.value; }"),
        "{main}"
    );
    assert!(main.contains("public B target = new B();"), "{main}");
    assert!(main.contains("return a.target.m(a);"), "{main}");

    let applied = instance_move(
        &fx,
        "int bare() { Object locked = target; return value + locked.hashCode(); }",
        "field",
        "field:target",
    );
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains(
            "int bare(A a) { Object locked = this; return a.value + locked.hashCode(); }"
        ),
        "{main}"
    );
}

#[test]
fn instance_method_that_compares_the_destination_is_refused() {
    let fx = fixture(
        r#"
class A {
    B target;
    int m(B b) { return b == null ? 0 : b.v; }
    int n() { return target != null ? target.v : 0; }
}
class B {
    int v;
}
"#,
    );
    for (needle, kind, id) in [
        ("int m(B b)", "parameter", "parameter:b"),
        (
            "int n() { return target != null ? target.v : 0; }",
            "field",
            "field:target",
        ),
    ] {
        let error = instance_move_error(&fx, needle, kind, id);
        assert!(
            error
                .iter()
                .any(|m| m.contains("compared") || m.contains("比较")),
            "{error:?}"
        );
    }
}

#[test]
fn instance_method_field_destination_strips_the_receiver_from_calls_too() {
    let fx = fixture(
        r#"
class A {
    B target = new B();
    int m() { return target.v + target.w(); }
}
class B {
    int v;
    int w() { return 2; }
}
"#,
    );
    let applied = instance_move(
        &fx,
        "int m() { return target.v + target.w(); }",
        "field",
        "field:target",
    );
    let main = text(&applied, "/Main.java");
    assert!(main.contains("int m() { return v + w(); }"), "{main}");
}

#[test]
fn instance_method_whose_this_only_names_static_members_needs_no_origin() {
    let fx = fixture(
        r#"
class A {
    static final int K = 3;
    static int helper() { return 1; }
    int m(B b) { return this.helper() + this.K + b.v; }
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(&fx, "int m(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("int m() { return A.helper() + A.K + v; }"),
        "{main}"
    );
}

#[test]
fn instance_method_body_anonymous_class_keeps_its_own_this_and_members() {
    let fx = fixture(
        r#"
class A {
    int value;
    String seen;
    int m(B b) {
        Runnable r = new Runnable() { public void run() { seen = getClass().getSimpleName() + value + (this instanceof Runnable); } };
        r.run();
        return b.v;
    }
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(&fx, "int m(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("seen = getClass().getSimpleName() + a.value + (this instanceof Runnable);"),
        "{main}"
    );
    assert!(main.contains("return v;"), "{main}");
    assert!(!main.contains("a.getClass()"), "{main}");
}

#[test]
fn instance_method_destination_in_an_anonymous_class_is_named_through_the_target() {
    let fx = fixture(
        r#"
class A {
    String log;
    int describe(B x) { return x.v; }
    int m(B b) {
        Runnable r = new Runnable() { int v; public void run() { describe(b); log = b.v; } };
        r.run();
        return 0;
    }
    int viaField() {
        Runnable r = new Runnable() { public void run() { log = target.v; } };
        r.run();
        return 0;
    }
    B target = new B();
}
class B {
    int v;
}
"#,
    );
    let applied = instance_move(&fx, "int m(B b)", "parameter", "parameter:b");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("a.describe(B.this); a.log = B.this.v;"),
        "{main}"
    );

    let applied = instance_move(&fx, "int viaField() {", "field", "field:target");
    let main = text(&applied, "/Main.java");
    assert!(
        main.contains("public void run() { a.log = B.this.v; }"),
        "{main}"
    );
}

#[test]
fn instance_method_destination_in_a_local_class_is_refused() {
    let fx = fixture(
        r#"
class A {
    int m(B b) {
        class Local { int go() { return b.v; } }
        return new Local().go();
    }
}
class B {
    int v;
}
"#,
    );
    let error = instance_move_error(&fx, "int m(B b)", "parameter", "parameter:b");
    assert!(
        error
            .iter()
            .any(|m| m.contains("nested class") || m.contains("嵌套类")),
        "{error:?}"
    );
}

#[test]
fn type_move_reuses_rewritten_direct_import_only_when_the_binding_is_unambiguous() {
    let fx = fixture(
        r#"
//- /a/Outer.java
package a;
public class Outer<T> { public static class Inner {} }
//- /a/Anchor.java
package a;
public class Anchor {}
//- /b/Target.java
package b;
public class Target {}
//- /c/User.java
package c;
import a.Outer; // keep
class User { Outer<String> value; }
//- /d/Shadowed.java
package d;
import a.Outer;
class Shadowed {
    static class Outer {}
    a.Outer<String> moved;
    Outer local;
}
//- /e/Wildcard.java
package e;
import a.*;
class Wildcard { Outer<String> moved; Anchor keep; }
//- /f/Suffix.java
package f;
import a.Outer.Inner;
class Suffix { Inner nested; }
"#,
    );
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Outer.java", "class Outer"),
        &choice("class", "b.Target"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let user = text(&applied, "/c/User.java");
    assert!(user.contains("import b.Target.Outer; // keep"), "{user}");
    assert!(
        user.contains("class User { Outer<String> value; }"),
        "{user}"
    );
    assert_eq!(user.matches("import b.Target.Outer;").count(), 1, "{user}");
    let shadowed = text(&applied, "/d/Shadowed.java");
    assert!(
        shadowed.contains("b.Target.Outer<String> moved;"),
        "{shadowed}"
    );
    assert!(shadowed.contains("Outer local;"), "{shadowed}");
    let wildcard = text(&applied, "/e/Wildcard.java");
    assert!(wildcard.contains("import a.*;"), "{wildcard}");
    assert!(wildcard.contains("Anchor keep;"), "{wildcard}");
    let suffix = text(&applied, "/f/Suffix.java");
    assert!(suffix.contains("import b.Target.Outer.Inner;"), "{suffix}");
    assert!(suffix.contains("Inner nested;"), "{suffix}");
}

#[test]
fn type_move_to_new_file_reuses_direct_import_without_duplicate() {
    let fx = fixture(
        r#"
//- /a/Outer.java
package a;
public class Outer { public static class Inner {} }
//- /c/User.java
package c;
import a.Outer.Inner; // keep
class User { Inner value; }
//- /d/Shadowed.java
package d;
import a.Outer.Inner;
class Shadowed {
    static class Inner {}
    a.Outer.Inner moved;
    Inner local;
}
"#,
    );
    let (change, _) = crate::move_refactoring::move_edit(
        &fx.db,
        crate::WindowScope::All,
        at_in(&fx, "/a/Outer.java", "class Inner"),
        &named_choice("newFile", "newFile", "Inner"),
        crate::MoveKind::Type,
    )
    .unwrap();
    let applied = apply(&fx, &change);
    let user = text(&applied, "/c/User.java");
    assert!(user.contains("import a.Inner; // keep"), "{user}");
    assert_eq!(user.matches("import a.Inner;").count(), 1, "{user}");
    assert!(user.contains("Inner value;"), "{user}");
    let shadowed = text(&applied, "/d/Shadowed.java");
    assert!(shadowed.contains("a.Inner moved;"), "{shadowed}");
    assert!(shadowed.contains("Inner local;"), "{shadowed}");
}
