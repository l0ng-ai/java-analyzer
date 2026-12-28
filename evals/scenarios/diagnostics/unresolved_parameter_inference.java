// The type of a parameter is not resolved: it can mention the type parameters of the method, so they
// are unknown and not Object.
import java.util.*;
import java.util.function.*;
import java.util.stream.*;
class UnresolvedParameterInference {
  static <V, T> List<T> execute(/*@execute*/Missing<V> c, Function<V, List<T>> f) { return null; }
  static <V> V first(/*@first*/Missing<V> c) { return null; }
  static <V> V supplied(Supplier</*@supplied*/Missing<V>> c, Consumer<V> f) { return null; }
  static <V> V known(/*@known*/Missing<String> c, V v) { return null; }
  // the same for a type in the method of a functional interface or of a method reference
  interface Step<A, B> { /*@step*/Missing<B> run(A a); }
  static <A, B> List<B> step(A a, Step<A, B> f) { return null; }
  static <A> A take(/*@take*/Missing<A> c) { return null; }
  static <A> List<A> all(/*@all*/Missing<A> c) { return null; }
  void through(/*@through*/Missing<String> cs, Stream</*@stream*/Missing<String>> s) {
    step("", x -> cs).get(0).getKey();
    s.map(UnresolvedParameterInference::take).map(x -> x.getKey()).toList();
    s.map(UnresolvedParameterInference::all).flatMap(List::stream).map(x -> x.getKey()).toList();
    s.map(x -> x.list()).flatMap(List::stream).map(x -> x.getKey()).toList();
  }
  void m(/*@param*/Missing<String> cs) {
    execute(cs, c -> { c.getKey(); return List.of(c.getKey()); });
    List<String> l = execute(cs, c -> List.of(c.getKey()));
    first(cs).getKey();
    var v = first(cs);
    v.getKey();
    supplied(() -> cs, c -> c.getKey());
    known(cs, "")./*@call*/getKey();
  }
}
//? diag unresolved-type execute
//? diag unresolved-type first
//? diag unresolved-type supplied
//? diag unresolved-type known
//? diag unresolved-type param
//? diag unresolved-type step
//? diag unresolved-type take
//? diag unresolved-type all
//? diag unresolved-type through
//? diag unresolved-type stream
//? diag unresolved-method call
//? diag exact
