// Subtypes that the type arguments of the matched value rule out don't need a case, as in javac:
// wildcards, type variables, bounds, record components, fields and accessors as the selector.
//- /app/Main.java
package app;

import java.util.List;
import java.util.Set;

class Main {
    sealed interface Expr<T> permits Num, Text, Pair {}
    record Num(int value) implements Expr<Integer> {}
    record Text(String value) implements Expr<String> {}
    record Pair<A>(A first, Expr<A> second) implements Expr<A> {}

    int nested(Expr<Integer> e) {
        return switch (e) {
            case Num(int v) -> v;
            case Pair<Integer>(var first, Num second) -> first;
            case Pair<Integer>(var first, Pair<Integer> second) -> first;
        };
    }

    int components(Expr<Integer> e) {
        return switch (e) {
            case Num n -> n.value();
            case Pair(Integer first, Expr<Integer> second) -> first;
        };
    }

    int wildcard(Expr<? extends Number> e) {
        return switch (e) {
            case Num n -> n.value();
            case Pair<? extends Number> p -> p.first().intValue();
        };
    }

    <N extends Number> int variable(Expr<N> e) {
        return switch (e) {
            case Num n -> n.value();
            case Pair<N>(N first, var second) -> first.intValue();
        };
    }

    record Both<T>(Expr<T> left, Expr<T> right) {}

    int pairs(Both<String> b) {
        return switch (b) {
            case Both<String>(Text l, Text r) -> 1;
            case Both<String>(Pair<String> l, Text r) -> 2;
            case Both<String>(var l, Pair<String> r) -> 3;
        };
    }

    record Holder(Expr<String> expr) {}

    int component(Holder h) {
        return switch (h) {
            case Holder(Text t) -> 1;
            case Holder(Pair<String> p) -> 2;
        };
    }

    private Expr<String> field;

    int field() {
        return switch (field) {
            case Text t -> 1;
            case Pair<String> p -> 2;
        };
    }

    int accessor(Holder h) {
        return switch (h.expr()) {
            case Text t -> 1;
            case Pair<String> p -> 2;
        };
    }

    sealed interface Shape<T> permits Bounded, Lists, Sets, Same {}
    record Bounded<T extends Number>(T value) implements Shape<T> {}
    record Lists<T>(List<T> values) implements Shape<List<T>> {}
    record Sets<T>(Set<T> values) implements Shape<Set<T>> {}
    record Same(int[] values) implements Shape<int[]> {}

    int bounds(Shape<List<String>> s) {
        return switch (s) {
            case Lists<String> l -> l.values().size();
        };
    }

    <U> int listOfVariable(Shape<List<U>> s) {
        return switch (s) {
            case Lists<U>(List<U> values) -> values.size();
        };
    }

    int missingNumber(Expr<? extends Number> e) {
        return /*@missingNumber*/switch (e) {
            case Num n -> n.value();
        };
    }

    int missingNested(Expr<Integer> e) {
        return /*@missingNested*/switch (e) {
            case Num n -> n.value();
            case Pair<Integer>(var first, Num second) -> first;
        };
    }

    <T> int unbounded(Expr<T> e) {
        return /*@unbounded*/switch (e) {
            case Num n -> n.value();
            case Pair<T> p -> 1;
        };
    }

    int superWildcard(Expr<? super Integer> e) {
        return switch (e) {
            case Num n -> n.value();
            case Pair<? super Integer> p -> 1;
        };
    }

    int missingComponent(Holder h) {
        return /*@missingComponent*/switch (h) {
            case Holder(Text t) -> 1;
        };
    }

    int missingAccessor(Holder h) {
        return /*@missingAccessor*/switch (h.expr()) {
            case Text t -> 1;
        };
    }

    @SuppressWarnings("rawtypes")
    int raw(Both b) {
        return /*@raw*/switch (b) {
            case Both(Text l, var r) -> 1;
            case Both(Pair l, var r) -> 2;
        };
    }
}
//? diag non-exhaustive-switch missingNumber
//? diag non-exhaustive-switch missingNested
//? diag non-exhaustive-switch unbounded
//? diag non-exhaustive-switch missingComponent
//? diag non-exhaustive-switch missingAccessor
//? diag non-exhaustive-switch raw
//? diag exact
