import java.io.Closeable;
import java.io.Serializable;

class ResourceTypes<X, C extends AutoCloseable> {
    static class Resource implements AutoCloseable { public void close() {} }

    void primitivesAndArrays(int p, Resource[] values) {
        try (/*@primitive*/int n = 1) {}
        try (/*@primitiveVar*/var n = true) {}
        try (/*@primitiveExpr*/p) {}
        try (/*@array*/Resource[] r = values) {}
        try (/*@arrayVar*/var r = values) {}
        try (/*@arrayExpr*/values) {}
        try (/*@trailingDimensions*/Resource r[] = null) {}
    }

    <T> void unbounded(T t) {
        try (/*@unbounded*/T x = t) {}
        try (/*@unboundedExpr*/t) {}
        try (/*@unboundedVar*/var x = t) {}
    }
    <T extends Object> void objectBound(T t) {
        try (/*@objectBound*/T x = t) {}
    }
    <T extends Number> void classBound(T t) {
        try (/*@classBound*/T x = t) {}
    }
    <T extends Runnable & Serializable> void intersectionBound(T t) {
        try (/*@intersectionBound*/T x = t) {}
    }
    <T extends Comparable<T>> void recursiveGenericBound(T t) {
        try (/*@recursiveGenericBound*/T x = t) {}
    }
    <U extends Runnable, T extends U> void transitiveBound(T t) {
        try (/*@transitiveBound*/T x = t) {}
    }
    void classParameter(X x) {
        try (/*@classParameter*/x) {}
    }

    <T extends AutoCloseable> void direct(T t) throws Exception {
        try (T x = t) {}
        try (t) {}
        try (var x = t) {}
    }
    <T extends Runnable & AutoCloseable> void intersection(T t) throws Exception {
        try (T x = t) {}
    }
    <T extends Resource & Runnable> void classIntersection(T t) {
        try (T x = t) {}
    }
    <U extends Closeable, T extends U> void transitive(T t) throws Exception {
        try (T x = t) {}
        try (t) {}
    }
    <T extends C> void classChain(T t) throws Exception {
        try (T x = t) {}
    }
    void ordinaryCloseable(Resource r) throws Exception {
        try (r) {}
        try (AutoCloseable a = null) {}
    }

    // Unknown or incomplete bounds must not produce a speculative mismatch.
    static class Incomplete extends Missing {}
    <T extends Incomplete> void incomplete(T t) {
        try (T x = t) {}
    }
    <T extends Missing> void missing(T t) {
        try (t) {}
    }
    <T extends Comparable<Missing>> void unknownTypeArgument(T t) {
        try (T x = t) {}
    }
    <T extends U, U extends T> void cyclicBound(T t) {
        try (T x = t) {}
    }
}
//? diag type-mismatch primitive
//? diag type-mismatch primitiveVar
//? diag type-mismatch primitiveExpr
//? diag type-mismatch array
//? diag type-mismatch arrayVar
//? diag type-mismatch arrayExpr
//? diag type-mismatch trailingDimensions
//? diag type-mismatch unbounded
//? diag type-mismatch unboundedExpr
//? diag type-mismatch unboundedVar
//? diag type-mismatch objectBound
//? diag type-mismatch classBound
//? diag type-mismatch intersectionBound
//? diag type-mismatch recursiveGenericBound
//? diag type-mismatch transitiveBound
//? diag type-mismatch classParameter
//? diag only type-mismatch
