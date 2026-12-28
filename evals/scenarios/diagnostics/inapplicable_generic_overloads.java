import java.util.*;
import java.util.function.*;

// Each overload is ruled out by its own bounds (JLS 18.5.1)
class InapplicableGenericOverloads {
  interface F<A> { }
  interface Q<A> { }
  static class B<A> { B(F<A> f) { } }
  static class H<A> implements Q<A> { H(F<A> f) { } }
  static <N extends Number> F<N> and(F<N> a, F<N> b) { return null; }
  static <N extends Number> F<N> and(F<N> a, N b) { return null; }
  static <N extends Number> F<N> and(N a, F<N> b) { return null; }
  static <A> F<A> of(A a) { return null; }
  void calls(BitSet s, F<Integer> f) {
    and(f, f);
    and(1, of(2));
    /*@none*/and(s, f);
    /*@poly*/and(s, of(1));
  }
  static class E<T> {
    // the parameter of a lambda with a declared target has a known type
    Function<F<T>, Q<T>> good() { return x -> new H<>(x); }
    Function<? super F<T>, ? extends Q<T>> bad() { return x -> /*@diamond*/new B<>(x); }
  }
  InapplicableGenericOverloads(ClassLoader l, String... n) { this/*@this*/(l, Arrays.asList(n)); }
  InapplicableGenericOverloads(ClassLoader l, List<BitSet> n) { }
}
//? diag argument-mismatch none
//? diag argument-mismatch poly
//? diag type-mismatch diamond
//? diag argument-mismatch this
//? diag exact
