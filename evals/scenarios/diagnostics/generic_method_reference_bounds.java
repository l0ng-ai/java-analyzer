import java.util.*;
import java.util.function.*;

// The declared bound of a method's own type parameter is seen from the receiver of the reference
class GenericMethodReferenceBounds<K, V> {
  interface W<A, B> { }
  static class C<K, V> {
    <K1 extends K, V1 extends V> C<K1, V1> weigher(W<? super K1, ? super V1> w) { return null; }
    <N extends V> N same(N n) { return n; }
  }
  void good(Optional<W<? super K, ? super V>> o, C<Object, ? super V> c, C<Object, Object> d, Optional<W<String, Number>> p, C<String, Number> e) {
    o.ifPresent(c::weigher);
    o.ifPresent(d::weigher);
    C<String, Number> f = p.map(e::weigher).get();
    Consumer<W<String, Number>> g = e::weigher;
    Function<Integer, Integer> h = e::same;
  }
  void bad(C<String, Number> e) {
    Optional.of("")./*@bound*/map(e::same);
  }
}
//? diag argument-mismatch bound
//? diag exact
