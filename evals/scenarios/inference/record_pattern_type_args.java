//- /app/Results.java
package app;

import java.util.ArrayList;
import java.util.List;
import java.util.function.Function;

sealed interface Result<T> permits Ok, Err {
    default <R> Result<R> map(Function<? super T, ? extends R> f) {
        return switch (this) {
            case Ok(var value, var all) -> new Ok<>(f.apply(value), List.of());
            case Err(var error) -> new Err<>(error);
        };
    }
}
record Ok<T>(T value, List<T> all) implements Result<T> {}
record Err<T>(Exception error) implements Result<T> {}

interface Source<T> {}
interface Boxed<T> {}
record Lists<E>(E first, List<E> rest) implements Source<List<E>> {}
record Tagged<T, X extends Number>(T value, X tag, List<X> tags) implements Source<T> {}
interface Shape { double area(); }
record Shapes<S extends Shape>(S shape, List<S> more) implements Source<S> {}
record Groups<S extends Shape>(S shape, List<S> more) implements Source<List<S>> {}
record Wrap<T>(Source<List<T>> source) implements Boxed<T> {}
record Both<T>(T value) implements Source<T>, Boxed<T> {}

class Results {
    int concrete(Result<String> r) {
        return switch (r) {
            case Ok(var /*@value*/value, var /*@all*/all) -> value./*@length*/length() + all.get(0).length();
            case Err(var e) -> e.getMessage().length();
        };
    }
    String written(Result<String> r) {
        return r instanceof Ok(String s, List<String> l) ? s + l.get(0).trim() : "";
    }
    <C extends Comparable<C>> int variable(Result<C> r, C other) {
        return r instanceof Ok(var /*@variable*/v, var l) ? v.compareTo(other) + l.get(0).compareTo(v) : 0;
    }
    <R extends Source<String> & Runnable> void bound(R r) {
        if (r instanceof Job(var /*@bound*/v)) v.length();
    }
    <X extends Source<?> & Boxed<? extends Number>> int twoBounds(X x) {
        return x instanceof Both(var /*@both*/v) ? v.intValue() : 0;
    }
    double wildcard(Result<? extends Number> r) {
        return r instanceof Ok(var /*@wildcard*/v, var /*@wildcards*/l) ? v.doubleValue() + l.get(0).intValue() : 0;
    }
    int nested(Result<Result<String>> r) {
        return r instanceof Ok(Ok(var /*@nested*/v, var l), var outer) ? v.length() + outer.size() : 0;
    }
    int structure(Source<List<String>> s) {
        return s instanceof Lists(var /*@element*/first, var rest) ? first.length() + rest.get(0).length() : 0;
    }
    int undetermined(Source<String> s) {
        return s instanceof Tagged(var v, var /*@free*/tag, var /*@frees*/tags) ? v.length() + tag.intValue() + tags.get(0).intValue() : 0;
    }
    double declaredBound(Source<?> s, Object o) {
        if (o instanceof Shapes(var shape, var /*@shapes*/more)) return shape.area() + more.get(0).area();
        return s instanceof Shapes(var shape, var more) ? shape.area() + more.get(0).area() : 0;
    }
    double nestedArgument(Source<?> s, Boxed<? extends Shape> r) {
        if (s instanceof Groups(var /*@group*/shape, var more)) return shape.area();
        return r instanceof Wrap(Groups(var /*@wrapped*/shape, var more)) ? shape.area() + more.get(0).area() : 0;
    }
    void reassigned(Result<? extends Number> r, Result<?> any) {
        if (r instanceof Ok(var v, var l)) { v = 1; l = new ArrayList<Integer>(); }
        if (any instanceof Ok(var v, var l)) { v = ""; l = new ArrayList<String>(); }
    }
    @SuppressWarnings({"rawtypes", "unchecked"})
    void raw(Ok ok, Result result) {
        if (ok instanceof Ok(var v, var /*@raw*/l)) { List<String> strings = l; }
        if (result instanceof Ok(var v, var l)) { List<String> strings = (List<String>) l; }
    }
    void errors(Result<String> r, Source<List<String>> s, Object o) {
        if (r instanceof Ok(/*@badComponent*/Integer v, var l)) {}
        if (r instanceof Ok(var v, var l)) { Integer i = /*@badValue*/v; }
        if (s instanceof Lists(var first, var rest)) first./*@badMember*/intValue();
        if (o instanceof Shapes(/*@badBound*/String shape, var more)) {}
        if (o instanceof Ok(var v, var l)) v./*@badObject*/length();
    }
}
record Job(String name) implements Source<String>, Runnable { public void run() {} }
//? hover value ~ "String value"
//? hover all ~ "List<String> all"
//? def length -> lib java.lang.String#length
//? hover variable ~ "C v"
//? hover bound ~ "String v"
//? hover both ~ "Number v"
//? hover wildcard ~ "Number v"
//? hover wildcards ~ "List<? extends Number> l"
//? hover nested ~ "String v"
//? hover element ~ "String first"
//? hover free ~ "Number tag"
//? hover frees ~ "List<? extends Number> tags"
//? hover shapes ~ "List<? extends Shape> more"
//? hover group ~ "Shape shape"
//? hover wrapped ~ "Shape shape"
//? hover raw ~ "List l"
//? diag type-mismatch badComponent
//? diag type-mismatch badBound
//? diag type-mismatch badValue
//? diag unresolved-method badMember
//? diag unresolved-method badObject
//? diag exact
