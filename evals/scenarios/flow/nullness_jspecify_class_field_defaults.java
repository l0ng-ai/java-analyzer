//- /org/jspecify/annotations/NullMarked.java lib:api
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target({ElementType.TYPE, ElementType.METHOD}) public @interface NullMarked {}
//- /org/jspecify/annotations/NullUnmarked.java lib:api
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target({ElementType.TYPE, ElementType.METHOD}) public @interface NullUnmarked {}
//- /org/jspecify/annotations/Nullable.java lib:api
package org.jspecify.annotations;
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) public @interface Nullable {}
//- /app/Contracts.java
package app;
import org.jspecify.annotations.*;
@NullMarked class Contracts<T> {
    String field = /*@init*/null;
    Box<@Nullable String> box = /*@container*/null;
    String scalar = /*@scalar*/null, array[] = null;
    @Nullable String optional = null;
    T typeVariable = null;
    void write(Contracts<T> other, @Nullable String p) {
        this.field = /*@assign*/null;
        other.field = /*@nullable_param*/p;
        if (p != null) other.field = p;
        optional = null;
    }
    @NullUnmarked void legacyWriter() { field = /*@writer*/null; }
    static class Nested { String field = /*@nested*/null; }
    @NullUnmarked static class Legacy {
        String field = null;
        @NullMarked static class Again { String field = /*@again*/null; }
    }
}
class Box<T> {}
class Unmarked extends Contracts<String> {
    String own = null;
    void write(Contracts<String> marked) { marked.field = /*@external*/null; }
}
class Counterfeit {
    @interface NullMarked {}
    @NullMarked static class Nested { String field = null; }
}
//? diag nullability-violation init
//? diag nullability-violation container
//? diag nullability-violation scalar
//? diag nullability-violation assign
//? diag nullability-violation nullable_param
//? diag nullability-violation writer
//? diag nullability-violation nested
//? diag nullability-violation again
//? diag nullability-violation external
//? diag only nullability-violation
//? diag only null-dereference
//? diag only nullable-dereference
//? diag only constant-condition
