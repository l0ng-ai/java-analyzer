import java.util.Arrays;
import java.util.List;

// Comparing these classes with their own supertypes leads back to the same comparison, or to ever longer
// types. The check has to end; javac rejects the same arguments or overflows its stack on them.
class SelfReferential {
    interface Box<Z> {}
    static class Cycle implements Box<Box<? super Cycle>> {}
    static abstract class Ordered implements Comparable<Comparable<? super Ordered>> {}
    static class Expands<X> implements Box<Box<? super Expands<Expands<X>>>> {}
    static class Twice<A, B> {}
    static class Doubles<X> implements Box<Box<? super Doubles<Twice<X, X>>>> {}

    Object either(Cycle c, Box<? super Cycle> box, boolean b) { return b ? c : box; }
    Object ordered(Ordered c, Comparable<? super Ordered> other, boolean b) { return b ? c : other; }
    void take(Box<? super Cycle> box) {}
    void take(Object o) {}
    void overloaded(Cycle c) { take(c); }
    List<?> elements(Cycle c, Box<? super Cycle> box) { return Arrays.asList(c, box); }
    List<?> expanding(Expands<String> c, Box<? super Expands<String>> box) { return Arrays.asList(c, box); }
    List<?> doubling(Doubles<String> c, Box<? super Doubles<String>> box) { return Arrays.asList(c, box); }

    static class Pair<P, Q extends Box<? super Expands<P>>> {}
    Pair<String, ? extends Expands<String>> notReported;
    static class Counted<T extends Number> {}
    Counted</*@after*/String> after;
}

// Every argument is compared again on every level: the number of comparisons must not grow exponentially
interface Wide<A, B, C, D, E, F, G, H> {}
abstract class Repeats implements Wide<
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>,
        Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats>> {
    static Wide<? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats, ? super Repeats> notReported(Repeats r) {
        return r;
    }
}

// Without `? super` a type is compared to the end, however large it is
class Large {
    static class P<A, B, C, D, E, F, G, H> {}
    static class Box<X> {}
    static class C1<X> extends Box<P<X, X, X, X, X, X, X, X>> {}
    static class C2<X> extends C1<P<X, X, X, X, X, X, X, X>> {}
    static class C3<X> extends C2<P<X, X, X, X, X, X, X, X>> {}
    static class C4<X> extends C3<P<X, X, X, X, X, X, X, X>> {}
    static class C5<X> extends C4<P<X, X, X, X, X, X, X, X>> {}
    Integer pick(Box<? extends Number> box) { return 0; }
    String pick(Object o) { return ""; }
    String chosen(C5<String> c) { return pick(c); }
    Box<? extends Number> wrong(C5<String> c) { return /*@large*/c; }
}
//? diag type-mismatch large
//? diag type-arg-out-of-bounds after
