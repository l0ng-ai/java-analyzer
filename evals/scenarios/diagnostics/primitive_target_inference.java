import java.util.*;
import java.util.function.*;

// Exact method references and explicitly typed lambdas bound a variable before the primitive target is
// looked at (JLS 18.5.2.1), so that the result is unboxed and widened
class PrimitiveTargetInference {
  static class K { Integer boxed() { return 1; } int prim() { return 1; } Long wide() { return 1L; } }
  static <T, V extends Comparable<? super V>> V max(Collection<T> c, Function<T, V> f) { return null; }
  static <V> V sup(Supplier<V> f) { return null; }
  static <V> V id(V v) { return v; }
  static void take(long l) { }
  long field = sup(() -> 1);
  <N extends Integer, M extends N> void good(List<K> l, K k, M m) {
    long a = max(l, K::boxed);
    double b = max(l, K::prim);
    float c = max(l, K::wide);
    long d = max(l, (K x) -> x.boxed());
    long e = sup(k::boxed);
    long f = sup(() -> sup(() -> 1));
    long g = l.isEmpty() ? max(l, K::boxed) : 1;
    long h = id(m);
    long[] all = {max(l, K::boxed), id(1)};
    take(max(l, K::boxed));
    LongSupplier s = () -> max(l, K::boxed);
    b += max(l, K::boxed);
  }
  long result(List<K> l) { return max(l, K::boxed); }
  void bad(List<K> l) {
    int a = /*@narrow*/max(l, K::wide);
    long b = max(l, x -> x./*@implicit*/boxed());
  }
}
//? diag type-mismatch narrow
//? diag type-mismatch implicit
//? diag exact
