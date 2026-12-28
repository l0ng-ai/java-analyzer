import java.util.function.*;

// The type parameters of the other overload are types of their own when overloads are compared (JLS 18.5.4)
class NestedOverloadInference {
  interface P<T> { }
  interface Case<T, R> { }
  static class M<T> { <R> R of(Case<? extends T, ? extends R> c) { return null; } }
  static <T> P<T> any() { return null; }
  static <T, R> Case<T, R> when(P<T> p, Function<? super T, ? extends R> f) { return null; }
  static <T, R> Case<T, R> when(P<T> p, R r) { return null; }
  int nested(M<Integer> m) { return m.of(when(any(), n -> n / 10)); }
  int value(M<Integer> m) { return m.of(when(any(), 3)); }
  Case<Integer, Integer> direct() { return when(any(), n -> n / 10); }
  int bad(M<Integer> m) { return m.of(when(any(), n -> n./*@gone*/gone())); }
}
//? diag unresolved-method gone
//? diag exact
