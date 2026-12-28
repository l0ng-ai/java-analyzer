// A method reference inside the generic method or class it names: its type parameters are inferred anew,
// they are not the ones in scope (JLS 15.13.1). And a wildcard bound that is still to be inferred.
import java.util.*;
import java.util.stream.*;
abstract class MethodRefEnclosing<V> {
  interface Gen {} interface Sig {} interface ClassSig extends Sig {}
  static class Factory<G extends Gen> {
    Factory(String name) {}
    static Stream<Factory<Gen>> all(Stream<String> names) { return names.map(Factory::new); }
  }
  static class RefSet<G extends Gen> extends HashSet<G> {
    RefSet() { super(8); }
    static <G extends Gen> Collector<G, ?, RefSet<G>> collector() { return Collectors.toCollection(RefSet::new); }
  }
  <S extends Sig> S map(S s, Optional<ClassSig> outer) {
    ClassSig c = outer.map(this::self).orElse(null);
    return s;
  }
  <S extends Sig> S self(S s) {
    Optional<ClassSig> outer = Optional.empty();
    ClassSig c = outer.map(this::self).orElse(null);
    String no = /*@wrong*/outer.map(this::self).orElse(null);
    return s;
  }
  abstract Class<V> top();
  Class<? extends V> code(Class<?> c) { return c.asSubclass(top()); }
}
//? diag type-mismatch wrong
//? diag exact
