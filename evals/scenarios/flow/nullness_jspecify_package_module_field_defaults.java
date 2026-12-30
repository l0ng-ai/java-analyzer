//- /app/src/main/java/shared/package-info.java module:app
@NullMarked
package shared;
import org.jspecify.annotations.NullMarked;
//- /app/src/main/java/shared/Main.java module:app
package shared;
import org.jspecify.annotations.Nullable;
class Main {
    String field = /*@package_init*/null;
    static String sharedField = "";
    @Nullable String optional = null;
    void assign(@Nullable String p) {
        field = /*@package_param*/p;
        if (p != null) field = p;
        sharedField = /*@static_field*/null;
        optional = null;
    }
    static class Nested { String field = /*@nested_package*/null; }
}
//- /app/src/test/java/shared/TestOnly.java module:app root:test
package shared;
class TestOnly { String field = null; }
//- /other/src/main/java/shared/Other.java module:other
package shared;
class Other { String field = null; }
//- /app/src/main/java/testscope/Main.java module:app
package testscope;
class Main { String field = null; }
//- /app/src/test/java/testscope/package-info.java module:app root:test
@org.jspecify.annotations.NullMarked package testscope;
//- /app/src/test/java/testscope/Test.java module:app root:test
package testscope;
class Test { String field = /*@test_package*/null; }
//- /marked/src/main/java/module-info.java module:marked
@org.jspecify.annotations.NullMarked
module marked {
    requires org.jspecify;
}
//- /marked/src/main/java/marked/api/Service.java module:marked
package marked.api;
import org.jspecify.annotations.*;
class Service<T> {
    String field = /*@module_init*/null;
    @Nullable String optional = null;
    T typeVariable = null;
    String[] array = null;
    @NullUnmarked class Legacy { String field = null; }
    @NullUnmarked void writer() { field = /*@module_assign*/null; }
}
//- /marked/src/main/java/marked/optout/package-info.java module:marked
@org.jspecify.annotations.NullUnmarked package marked.optout;
//- /marked/src/main/java/marked/optout/Legacy.java module:marked
package marked.optout;
class Legacy { String field = null; }
@org.jspecify.annotations.NullMarked class Again { String field = /*@class_restart*/null; }
//- /marked/src/main/java/marked/optout/sub/Child.java module:marked
package marked.optout.sub;
class Child { String field = /*@subpackage*/null; }
//- /marked/src/main/java/marked/plain/package-info.java module:marked
package marked.plain;
//- /marked/src/main/java/marked/plain/Plain.java module:marked
package marked.plain;
class Plain { String field = /*@module_fallback*/null; }
//- /marked/src/test/java/marked/api/ServiceTest.java module:marked root:test
package marked.api;
class ServiceTest { String field = null; }
//- /plain/src/main/java/plain/Plain.java module:plain
package plain;
class Plain { String field = null; }
//- /annotations/src/main/java/module-info.java module:annotations
module org.jspecify {
    exports org.jspecify.annotations;
}
//- /annotations/src/main/java/org/jspecify/annotations/NullMarked.java module:annotations
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target({ElementType.TYPE, ElementType.METHOD, ElementType.PACKAGE, ElementType.MODULE}) public @interface NullMarked {}
//- /annotations/src/main/java/org/jspecify/annotations/NullUnmarked.java module:annotations
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target({ElementType.TYPE, ElementType.METHOD, ElementType.PACKAGE}) public @interface NullUnmarked {}
//- /annotations/src/main/java/org/jspecify/annotations/Nullable.java module:annotations
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) public @interface Nullable {}
//? module app annotations
//? module other annotations
//? module marked annotations
//? module plain
//? module annotations
//? level 21
//? diag nullability-violation package_init
//? diag nullability-violation package_param
//? diag nullability-violation static_field
//? diag nullability-violation nested_package
//? diag nullability-violation test_package
//? diag nullability-violation module_init
//? diag nullability-violation module_assign
//? diag nullability-violation class_restart
//? diag nullability-violation subpackage
//? diag nullability-violation module_fallback
//? diag only nullability-violation
