//! 查找方法引用时按接收者类型排除不相干的调用：该找到的一处不少。

use base_db::{Db, WindowScope};
use ide_db::record_executions;
use test_fixture::fixture;

use crate::{
    references::{self, ReferenceItem},
    usage_cache::UsageCache,
    FilePosition,
};

fn find(db: &dyn Db, position: FilePosition) -> Vec<ReferenceItem> {
    references::find_all_refs_cached(
        db,
        WindowScope::All,
        &UsageCache::default(),
        position,
        false,
        false,
    )
    .unwrap()
}

/// 光标处方法的引用正好是标了 `/*R*/` 的那些。
fn check(source: &str) {
    const MARK: &str = "/*R*/";
    let fx = fixture(source);
    let (_, file_id, offset) = fx.position();
    let position = FilePosition { file_id, offset };
    let mut found: Vec<_> = find(&fx.db, position)
        .iter()
        .map(|r| (r.file_id, usize::from(r.range.start())))
        .collect();
    found.sort();
    let mut expected: Vec<_> = fx
        .files
        .iter()
        .flat_map(|file| {
            let text: &str = file.source.text(&fx.db);
            text.match_indices(MARK)
                .map(|(at, _)| (file.file_id, at + MARK.len()))
                .collect::<Vec<_>>()
        })
        .collect();
    expected.sort();
    assert_eq!(found, expected);
}

#[test]
fn a_private_field_of_a_superclass_does_not_hide_a_static_import_or_a_type() {
    check(
        r#"
//- /p/Consts.java
package p;
public class Consts { public static final Base SHARED = new Base(); public static Base make() { return new Base(); } }
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } Base make() { return null; } }
class Hide { private Other SHARED; private Other Consts; }
//- /p/Use.java
package p;
import static p.Consts.SHARED;
class Use extends Hide { String m() { return SHARED./*R*/get() + Consts.make()./*R*/get(); } }
"#,
    );
}

#[test]
fn a_package_private_field_of_another_package_is_not_inherited() {
    check(
        r#"
//- /q/Hide.java
package q;
public class Hide { Other item; }
class Other { public String get() { return ""; } }
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Outer { Base item; class In extends q.Hide { String m() { return item./*R*/get(); } } }
"#,
    );
}

#[test]
fn an_interface_constant_is_found_past_a_private_superclass_field() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } }
class Hide { private Other item; }
interface Items { Base item = new Base(); }
class Use extends Hide implements Items { String m() { return item./*R*/get(); } }
"#,
    );
}

#[test]
fn a_member_class_hides_names_of_the_enclosing_class() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } }
class Outer {
    Other item; Base both;
    class In { Base item; String m() { return item./*R*/get() + Outer.this.item.get() + both./*R*/get(); } }
    class Own extends Other { String m() { return get() + this.get(); } }
    class Sub extends Base { String m() { return /*R*/get() + this./*R*/get() + super./*R*/get(); } }
}
"#,
    );
}

#[test]
fn default_methods_and_overrides_up_and_down_the_hierarchy() {
    check(
        r#"
//- /p/Use.java
package p;
interface Named { default String g$0et() { return ""; } default Named self() { return this; } }
class Base implements Named {}
class Sub extends Base { public String get() { return ""; } }
class Other { String get() { return ""; } }
class Use {
    String m(Named n, Base b, Sub s, Other o) { return n./*R*/get() + b./*R*/get() + s./*R*/get() + o.get() + s.self()./*R*/get(); }
    String anon() { return new Named() { String x() { return /*R*/get(); } }./*R*/get(); }
}
"#,
    );
}

#[test]
fn generic_and_raw_receivers() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Sub extends Base {}
class Other { String get() { return ""; } }
class Box<T extends Base> { T item; T item() { return item; } <U extends Base> U same(U u) { return u; } String m() { return item./*R*/get() + item()./*R*/get() + same(item)./*R*/get(); } }
class Use {
    String m(Box<Sub> box, Box raw, java.util.List<Base> list, java.util.List<Other> others) {
        return box.item./*R*/get() + box.item()./*R*/get() + raw.item()./*R*/get() + raw.item./*R*/get() + list.get(0)./*R*/get() + others.get(0).get();
    }
    String diamond() { return new Box<>().item()./*R*/get() + new Box<Sub>().item()./*R*/get(); }
}
"#,
    );
}

#[test]
fn variables_patterns_and_lambda_parameters_shadow_fields() {
    check(
        r#"
//- /p/Use.java
package p;
interface Fn<A> { String run(A a); }
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } }
class Use {
    Other v; Base f;
    String local() { { Base v = new Base(); v./*R*/get(); } return v.get(); }
    String inferred() { var v = new Base(); var w = f; return v./*R*/get() + w./*R*/get(); }
    String lambda() { Fn<Base> a = v -> v./*R*/get(); Fn<Base> b = (Base v) -> v./*R*/get(); return a.run(f) + b.run(f); }
    String pattern(Object o) { if (o instanceof Base v && v./*R*/get() != null) return v./*R*/get(); return v.get(); }
    String array(Base[] many, Base... more) { return many[0]./*R*/get() + more[0]./*R*/get(); }
    String each(java.util.List<Base> l) { String s = ""; for (Base v : l) s += v./*R*/get(); for (var v : l) s += v./*R*/get(); return s; }
}
"#,
    );
}

#[test]
fn method_references_and_chains() {
    check(
        r#"
//- /p/Use.java
package p;
interface Fn<A> { String run(A a); }
interface Get { String run(); }
class Base { String g$0et() { return ""; } Base next() { return this; } static Base of() { return new Base(); } }
class Other { String get() { return ""; } Other next() { return this; } Base base() { return null; } }
class Sub extends Base { Get s = super::/*R*/get; Get t = this::/*R*/get; }
class Use {
    Fn<Base> a = Base::/*R*/get; Fn<Other> b = Other::get; Fn<Sub> c = Sub::/*R*/get;
    String m(Base x, Other y) { Get g = x::/*R*/get; Get h = y::get; return x.next().next()./*R*/get() + y.next().get() + y.next().base()./*R*/get() + Base.of()./*R*/get() + p.Base.of()./*R*/get(); }
}
"#,
    );
}

#[test]
fn records_and_enum_constant_bodies() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
record Rec(Base base) { Rec { base./*R*/get(); } String m() { return base()./*R*/get() + base./*R*/get(); } }
enum Kind { A { String m() { return x./*R*/get() + own()./*R*/get(); } Base own() { return x; } }; Base x = new Base(); String m() { return ""; } }
"#,
    );
}

#[test]
fn statically_imported_methods() {
    check(
        r#"
//- /p/Util.java
package p;
public class Util { public static String g$0et() { return ""; } }
//- /p/One.java
package p;
import static p.Util./*R*/get;
class One { String m() { return /*R*/get(); } }
//- /p/All.java
package p;
import static p.Util.*;
class All { String m() { return /*R*/get(); } }
class Own { String get() { return ""; } String m() { return get(); } }
"#,
    );
}

#[test]
fn members_generated_by_lombok() {
    check(
        r#"
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/val.java
package lombok;
public @interface val {}
//- /p/Use.java
package p;
import lombok.Getter;
import lombok.val;
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } }
@Getter class Holder { Base base; Other other; }
class Use { String m(Holder h) { val v = h.getBase(); return h.getBase()./*R*/get() + h.getOther().get() + v./*R*/get(); } }
"#,
    );
}

#[test]
fn receivers_whose_declared_type_does_not_resolve_and_broken_code() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } Base next() { return this; } }
class Partial extends Missing { Base base; }
class Use {
    Missing gone;
    String m(Partial p) { return gone.get() + p.base./*R*/get() + p.get(); }
    void broken(Base b) { b./*R*/get(; }
}
"#,
    );
}

#[test]
fn calls_with_the_wrong_number_of_arguments_stay_references() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et(int added) { return ""; } }
class Other { String get(int a) { return ""; } }
class Use { String m(Base b, Other o) { return b./*R*/get() + b./*R*/get(1, 2) + o.get(1); } }
"#,
    );
}

#[test]
fn members_of_a_compact_source_file() {
    check(
        r#"
//- /Main.java
String g$0et() { return ""; }
void main() { /*R*/get(); }
class In { String m() { return /*R*/get(); } }
class Own { String get() { return ""; } String m() { return get(); } }
"#,
    );
}

#[test]
fn names_declared_elsewhere_in_the_member_do_not_hide_a_static_import() {
    check(
        r#"
//- /p/Consts.java
package p;
public class Consts { public static final Base SHARED = new Base(); }
class Base { String g$0et() { return ""; } Other[] list() { return null; } }
class Other { String get() { return ""; } Base[] list() { return null; } }
//- /p/Use.java
package p;
import static p.Consts.SHARED;
class Use {
    void field() { Object o = new Object() { Other SHARED; }; SHARED./*R*/get(); }
    void component() { record Rec(Other SHARED) {} SHARED./*R*/get(); }
    void before() { SHARED./*R*/get(); Other SHARED = new Other(); SHARED.get(); }
    void sibling() { { Other SHARED = new Other(); SHARED.get(); } SHARED./*R*/get(); }
}
//- /p/Loop.java
package p;
import static p.Items.*;
class Items { static Many many; }
class Many { Other[] get() { return null; } }
class Loop { void m() { for (Other SHARED : new Other[0]) SHARED.get(); for (Base b : new Base[0]) b./*R*/get(); } }
"#,
    );
}

#[test]
fn escaped_variable_names() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } }
class Use { Other v; String m() { Base \u0076 = new Base(); return v./*R*/get(); } }
"#,
    );
}

#[test]
fn wildcards_multi_catch_resources_and_switch_patterns() {
    check(
        r#"
//- /p/Use.java
package p;
interface Named { String g$0et(); }
class Base implements Named, AutoCloseable { public String get() { return ""; } public void close() {} }
class Sub extends Base {}
class Other { String get() { return ""; } }
class Bad extends RuntimeException implements Named { public String get() { return ""; } }
class Worse extends RuntimeException implements Named { public String get() { return ""; } }
class Box<T extends Base> { T item; }
class Use {
    Other v;
    String wild(Box<? extends Sub> a, Box<?> b, Box<? super Sub> c) { return a.item./*R*/get() + b.item./*R*/get() + c.item./*R*/get(); }
    String caught() { try { return v.get(); } catch (Bad | Worse v) { return v./*R*/get(); } }
    String resource() { try (Base v = new Base()) { return v./*R*/get(); } }
    String loop() { for (Base v = new Base(); ; ) { return v./*R*/get(); } }
    String cases(Object o) { return switch (o) { case Base v -> v./*R*/get(); case Other v -> v.get(); default -> v.get(); }; }
}
"#,
    );
}

#[test]
fn unqualified_calls_to_methods_of_an_enclosing_class() {
    check(
        r#"
//- /p/Use.java
package p;
class Outer { String g$0et() { return ""; } class In { String m() { return /*R*/get(); } } }
class Far { String get() { return ""; } class In { String m() { return get(); } } }
"#,
    );
}

#[test]
fn methods_that_override_a_method_of_object() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { public String to$0String() { return ""; } }
class Other {}
class Use { String m(Base b, Object o, Other x) { return b./*R*/toString() + o./*R*/toString() + x./*R*/toString(); } }
"#,
    );
}

#[test]
fn types_named_inside_a_diamond_anonymous_class() {
    check(
        r#"
//- /p/Use.java
package p;
class Item { String get() { return ""; } }
class Holder<T> { static class Item { String g$0et() { return ""; } } }
class Use { Object m() { return new Holder<>() { String x() { return new Item()./*R*/get(); } }; } }
"#,
    );
}

#[test]
fn an_inaccessible_field_gives_way_to_a_member_type() {
    check(
        r#"
//- /p/Use.java
package p;
class C { private static Object X; static class X { static void h$0it() {} } }
class Use { void f() { C.X./*R*/hit(); } }
"#,
    );
}

#[test]
fn methods_that_are_not_inherited_do_not_hide_others_in_a_chain() {
    check(
        r#"
//- /p/Use.java
package p;
class R { void h$0it() {} }
class Parent { private Object make() { return null; } }
interface Factory { R make(); }
abstract class Use extends Parent implements Factory { void f() { make()./*R*/hit(); } }
class Outer { R make() { return null; } class In extends Parent { void f() { make()./*R*/hit(); } } }
"#,
    );
}

#[test]
fn results_of_generic_and_overloaded_methods_in_a_chain() {
    check(
        r#"
//- /p/Use.java
package p;
class R { void h$0it() {} }
abstract class Box<X, Y extends Number> {
    abstract <Z extends Number> Box<Y, Z> push(Z z);
    abstract Object pick(X x);
    abstract R pick(Y y);
    void f(Box<Object, Number> b, Integer i, Double d) { b.push(i).push(d).pick(d)./*R*/hit(); }
}
"#,
    );
}

#[test]
fn a_multi_catch_parameter_has_the_common_supertype() {
    check(
        r#"
//- /p/Use.java
package p;
class R { void h$0it() {} }
class E extends RuntimeException { R item; }
class A extends E { Object item; }
class B extends E {}
class Use { void f() { try { } catch (A | B e) { e.item./*R*/hit(); } } }
"#,
    );
}

#[test]
fn a_variable_is_looked_up_only_after_its_declaration() {
    check(
        r#"
//- /p/Use.java
package p;
class Factory { static Object h$0it(int x) { return null; } }
class Other { Object hit() { return null; } }
class Use {
    void f() { Object Factory = Factory./*R*/hit(); }
    void g() { for (Object Factory : (Object[]) Factory./*R*/hit(1)) { } }
    void h() { Other a = new Other(), b = (Other) a.hit(); }
    Factory late;
    void i(int[] all) { for (int one : all) Object late; late./*R*/hit(); }
}
"#,
    );
}

#[test]
fn type_parameters_and_packages_used_as_qualifiers() {
    check(
        r#"
//- /p/Use.java
package p;
class A { static void h$0it() {} }
class Holder { Object A; }
class Use<T extends A> {
    void f() { T./*R*/hit(); Object T = null; }
    void g() { p.A./*R*/hit(); Holder p = null; }
}
"#,
    );
}

#[test]
fn a_class_body_between_a_variable_and_its_use() {
    check(
        r#"
//- /p/Use.java
package p;
class R { void h$0it() {} }
class Has { R v; }
class Use { void f(Object v) { new Has() { void g() { v./*R*/hit(); } }; } }
"#,
    );
}

#[test]
fn a_package_with_the_name_of_a_class_in_the_unnamed_package() {
    check(
        r#"
//- /p.java
public class p { public static Object A; }
//- /p/A.java
package p;
public class A { public static void h$0it() {} }
//- /q/Use.java
package q;
class Use { void f() { p.A./*R*/hit(); } }
"#,
    );
}

#[test]
fn results_of_generic_methods_called_on_directly() {
    check(
        r#"
//- /p/Use.java
package p;
class R { void h$0it() {} }
class Box<T> { T item; void hit() {} }
class Use {
    <T> Box<T> box(T t) { return null; }
    <T> T same(T t) { return t; }
    void f(R r) { box(r).hit(); box(r).item./*R*/hit(); same(r)./*R*/hit(); }
}
"#,
    );
}

#[test]
fn a_supertype_named_through_an_inherited_member_type() {
    check(
        r#"
//- /p/Use.java
package p;
interface I { class B { public void h$0it() {} } }
class C extends C.B implements I {}
class Use { void f(C c) { c./*R*/hit(); } }
"#,
    );
}

#[test]
fn getclass_depends_on_the_receiver() {
    check(
        r#"
//- /java/lang/Object.java
package java.lang;
public class Object { public final native Class getClass(); }
//- /java/lang/Class.java
package java.lang;
public final class Class<T> { public native T newInstance(); }
//- /p/Use.java
package p;
class R { void h$0it() {} void f() { getClass().newInstance()./*R*/hit(); } }
"#,
    );
}

#[test]
fn old_style_arrays_and_varargs() {
    check(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Use {
    Base field;
    String m(Base[] a, Base b[], Base... c) { Base d[] = b; return a[0]./*R*/get() + b[0]./*R*/get() + c[0]./*R*/get() + d[0]./*R*/get() + d.clone()[0]./*R*/get(); }
}
"#,
    );
}

/// 声明的类型和目标无关的调用，所在的方法体不推断。
#[test]
fn unrelated_receivers_do_not_infer_their_bodies() {
    let fx = fixture(
        r#"
//- /p/Use.java
package p;
class Base { String g$0et() { return ""; } }
class Other { String get() { return ""; } Other next() { return this; } }
class Use {
    Other field;
    String a(Other o) { return o.get() + o.next().get(); }
    String b() { return field.get() + this.field.get(); }
    String c() { Other local = new Other(); return local.get() + new Other().get(); }
    String related(Base b) { return b.get(); }
}
"#,
    );
    let (_, file_id, offset) = fx.position();
    let (refs, executions) =
        record_executions(&fx.db, || find(&fx.db, FilePosition { file_id, offset }));
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert_eq!(executions.count("infer_tracked"), 1, "{executions:?}");
}
