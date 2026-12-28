import java.util.*;
import java.util.function.*;

// Function types whose parameters are known, members of a raw reference, and wildcards of a function type
class KnownFunctionTypes {
  static <T> T f(Function<String, T> fn) { return null; }
  static <A, R> R g(A a, Function<A, R> fn) { return null; }
  static <T> T get(Supplier<T> s) { return null; }
  static class Box<T> {
    Box(int size) { }
    List<String> names() { return null; }
    <U> U with(T t) { return null; }
  }
  interface Each<T extends Number> { void run(List<T> l); }
  void good(Optional<Box<Integer>> o) {
    long a = f(s -> s.length());
    long b = f(Integer::valueOf);
    String c = o.map(Box::names).get().get(0);
    Each<?> d = l -> { List<Number> n = l; };
  }
  void bad(Optional<Box<Integer>> o) {
    long a = /*@waits*/g("", t -> 1);
    List<Integer> b = /*@names*/o.map(Box::names).get();
    BiConsumer<Box<String>, Integer> c = /*@receiver*/Box::with;
    Object d = List.of(get(/*@arity*/Box::new));
  }
}
class Links {
  Links next() { return this; }
  Links many(boolean b) {
    return (b ? this : this).next().next().next().next().next().next().next().next().next().next()
        .next().next().next().next().next().next().next().next().next().next().next().next().next().next();
  }
}
class Itself</*@cycle*/T extends T> {
  static <X> X id(X x) { return x; }
  int unbox(T t) { return id(t); }
}
//? diag type-mismatch waits
//? diag type-mismatch names
//? diag type-mismatch receiver
//? diag type-mismatch arity
//? diag cyclic-inheritance cycle
//? diag exact
