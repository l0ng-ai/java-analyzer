import java.util.List;
import java.util.Map;

class WildcardNextToArgument {
    enum Key {}
    static class Job<J extends Job<J, R>, R extends Run<J, R>> {}
    static class Run<J extends Job<J, R>, R extends Run<J, R>> {}
    static class Build extends Run<Project, Build> {}
    static class Project extends Job<Project, Build> {}
    void discard(Job</*@job*/String, ?> job) {}
    Job<?, /*@run*/String> badRun;
    Job<?, ?> goodJob;
    Job<Project, Build> goodProject;
    List<Job</*@nested*/Key, ?>> badNested;
    <G extends Job<G, ?>> Job<G, ?> goodVariable(Object o) { return (Job<G, ?>) o; }

    static class Pair<A, B extends List<? extends A>> {}
    Pair<Number, List<Integer>> goodPair;
    Pair<Number, /*@pair*/List<String>> badPair;
    Pair<?, List<String>> goodAnyPair;
    static class Index<K extends Comparable<K>, V extends Map<K, ?>> {}
    Index<String, Map<String, ?>> goodIndex;
    Index<String, /*@index*/Map<Integer, ?>> badIndex;
}

class WildcardInDeclaredBound {
    static class Sorted<T extends Comparable<? super T>> {}
    Sorted<String> goodString;
    Sorted<java.sql.Timestamp> goodInherited;
    Sorted</*@sorted*/Number> badSorted;
    static class Types<T extends Class<? extends Number>> {}
    Types<Class<Integer>> goodType;
    Types</*@type*/Class<String>> badType;

    // The wildcard of a type argument has the bound its class declares
    interface Numbers<E extends Number> extends List<E> {}
    static class Sum<T extends List<? extends Number>> {}
    Sum<Numbers<?>> goodCaptured;
    Sum</*@sum*/List<String>> badSum;
}

class TypeVariableArgument<V, N extends Number, M extends N, S extends Comparable<S>> {
    static class Box<T extends Number> {}
    Box</*@variable*/V> bad;
    Box<N> good;
    Box<M> goodThroughVariable;
    Box</*@array*/V[]> badArray;
    Box</*@list*/List<V>> badList;
    WildcardInDeclaredBound.Sorted<S> goodSorted;
    WildcardInDeclaredBound.Sorted</*@unsorted*/N> badSorted;
    static <X> Box</*@method*/X> make() { return null; }
}

// The arguments differ only in wildcards, or the wildcard stands for the bound of its own type parameter
class SameAfterCapture {
    static class Variable<T extends java.lang.reflect.TypeVariable<? extends java.lang.reflect.GenericDeclaration>> {}
    <V extends java.lang.reflect.TypeVariable<?>> void f(Variable<V> v) {}
    interface View<T extends Number> {}
    static class Views<T extends List<View<?>>> {}
    Views<List<View<? extends Number>>> goodViews;
    static class Exact<T extends View<Number>> {}
    Exact<View<? super Number>> goodExact;
    Exact</*@exact*/View<Integer>> badExact;
}

// Comparing E with the bound leads back to the same comparison: this must end, with or without an error
abstract class E implements Comparable<Comparable<? super E>> {
    WildcardInDeclaredBound.Sorted<E> notReported;
}

// The same with several arguments: the number of comparisons must not grow exponentially
interface Args6<A1, A2, A3, A4, A5, A6> {}
abstract class Wide6 implements Args6<
        Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>,
        Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>,
        Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>,
        Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>,
        Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>,
        Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>> {
    static class Bound<T extends Args6<? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6, ? super Wide6>> {}
    Bound<Wide6> notReported;
}
interface Args8<A1, A2, A3, A4, A5, A6, A7, A8> {}
abstract class Wide8 implements Args8<
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>,
        Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>> {
    static class Bound<T extends Args8<? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8, ? super Wide8>> {}
    Bound<Wide8> notReported;
}

// The type argument doubles in size with every step
class Twice<A, B> {}
interface Growing<A, B, C> {}
abstract class Grows<X> implements Growing<List<?>, Growing<List<?>, ? super Grows<Twice<X, X>>, Twice<X, X>>, X> {
    static class Bound<T extends Growing<List<String>, ? super Grows<Twice<String, String>>, String>> {}
    Bound<Grows<String>> notReported;
}

class Outer {
    class Node<V> {}
}
class Node<T extends Number> {
    <V> Object memberOfOuter(Outer outer) { return outer.new Node<V>(); }
}
//? diag type-arg-out-of-bounds job
//? diag type-arg-out-of-bounds run
//? diag type-arg-out-of-bounds nested
//? diag type-arg-out-of-bounds pair
//? diag type-arg-out-of-bounds index
//? diag type-arg-out-of-bounds sorted
//? diag type-arg-out-of-bounds type
//? diag type-arg-out-of-bounds sum
//? diag type-arg-out-of-bounds variable
//? diag type-arg-out-of-bounds array
//? diag type-arg-out-of-bounds list
//? diag type-arg-out-of-bounds unsorted
//? diag type-arg-out-of-bounds method
//? diag type-arg-out-of-bounds exact
//? diag exact
