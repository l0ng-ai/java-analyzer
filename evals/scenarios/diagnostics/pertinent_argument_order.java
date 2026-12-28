import java.util.*;
import java.util.function.*;

// Exact method references bound the variables before implicitly typed lambdas are looked at, and the lambdas
// of a nested call do not decide whether the outer method is applicable (JLS 15.12.2.2, 18.5.1)
class PertinentArgumentOrder {
  interface Rq { }
  interface Rs { }
  static class Res implements Rs { int n() { return 1; } }
  static class Build<Q extends Rq, R extends Rs> { }
  static class ResBuild extends Build<Rq, Res> { }
  record Pair<A, B>(A a, B b) { static <A, B> Pair<A, B> of(A a, B b) { return null; } }
  static class Int extends Number { public int intValue() { return 0; } public long longValue() { return 0; } public float floatValue() { return 0; } public double doubleValue() { return 0; } }
  @SafeVarargs static <Q extends Rq, R extends Rs> void send(Consumer<R> c, Build<Q, R>... b) { }
  static <T> void two(Consumer<T> a, Consumer<T> b) { }
  static <T, L extends List<T>> void run(L l, Consumer<L> a) { }
  static <U, V> List<U> map(List<V> l, Function<U, V> f) { return null; }
  void text(String s) { }
  void flag(boolean b) { }
  void good(List<ResBuild> l, List<String> s, Consumer<List<String>> c) {
    two(x -> x.length(), this::text);
    two(x -> x.booleanValue(), this::flag);
    send(r -> r.n(), l.toArray(ResBuild[]::new));
    run(map(s, r -> r.trim()), c::accept);
    List<Pair<Number, Predicate<Long>>> p = List.of(Pair.of(new Int(), x -> x == 3), Pair.of(1, x -> x < 3));
  }
  Comparator<String> raw(Comparator c) { return Collections.reverseOrder(Comparator.comparing((String s) -> s.length(), c)); }
  static <K, V, M extends Map<K, V>> M into(Function<String, K> k, Function<String, V> v, Supplier<M> m) { return null; }
  Object supplied() { return into(x -> x, x -> new ArrayList<>(), () -> new HashMap<String, List<Object>>()); }
  void bad() {
    two(x -> x./*@gone*/gone(), this::text);
    two(x -> x./*@length*/length(), this::flag);
  }
}
//? diag unresolved-method gone
//? diag unresolved-method length
//? diag exact
