// Arguments whose type or readiness does not depend on the call around them (JLS 15.13.1, 15.25, 18.5.2).
//- /StandaloneArguments.java
import java.util.*;
import java.util.function.*;
import java.util.stream.*;

class StandaloneArguments {
  static class Box<T extends Number> {
    static <T extends Number> Box<? extends T> of(T value) { return null; }
  }
  static class Lists<E extends CharSequence, L extends List<E>> {
    L all;
  }
  interface Source {
    List<?> values();
  }
  static <A, B, R> R apply(A a, B b, BiFunction<A, B, R> f) { return null; }
  static <A, B, C> C then(A a, Function<A, B> f, Function<B, C> g) { return null; }

  String collector(Stream<String> names) {
    return names.collect(Collectors.collectingAndThen(Collectors.mapping(x -> x, Collectors.toList()), List::getFirst));
  }
  Box<? extends Integer> assigned = Box.of(1);
  Box<? extends Comparable<Integer>> comparable = Box.of(1);
  Box<Integer> bound = Objects.requireNonNull(Box.of(1));
  int dependent(Lists<?, ?> lists) {
    return lists.all.get(0).length();
  }
  static class Copy<E extends CharSequence, L extends List<E>> extends Lists<E, L> {
    Copy(Lists<E, L> from) {}
  }
  interface Step<A extends Number, F extends Function<? super A, ? extends A>> {}
  static <A extends Number, F extends Function<? super A, ? extends A>> A apply(Step<A, F> step) { return null; }
  int step(Step<?, ?> step) {
    return apply(step).intValue();
  }
  static class Keyed<K, V, M extends Map<K, V>> {
    Keyed(Keyed<K, V, M> other) {}
  }
  static <K, V, M extends Map<K, V>> void index(Keyed<K, V, M> keyed) {}
  Keyed<?, ?, ?> copy(Keyed<?, ?, ?> keyed, Keyed<? extends Number, ? extends Number, ?> numbers) {
    index(keyed);
    index(numbers);
    return new Keyed<>(keyed);
  }
  interface Entity<I> { I id(); }
  static class Repository<I extends Number, E extends Entity<I>, L extends List<E>> { L all; }
  static class Range<T extends Comparable<T>, L extends List<T>> { L all; }
  int id(Repository<?, ?, ?> repository) {
    return repository.all.get(0).id().intValue();
  }
  Object largest(Range<?, ?> range) {
    return range.all.get(0).compareTo(null) > 0 ? null : Collections.max(range.all);
  }
  static class Two<A extends Number, B extends Number, L extends List<B>> {
    A a; L all;
  }
  int independent(Two<?, ?, ?> two) {
    return two.a.intValue() + two.all.get(0).intValue();
  }
  Lists<?, ?> copy(Lists<?, ?> lists) {
    return lists instanceof Copy ? lists : new Copy<>(lists);
  }
  List<String> anonymous = Optional.of(1).map(i -> new Source() {
    public List<String> values() { return null; }
  }).get().values();
  static class Raw<T> extends ArrayList {}
  String unchecked = Objects.requireNonNull(Collections.checkedList(new Raw<>(), String.class)).get(0);

  void invalid(boolean b, Optional<Integer> number) {
    long wide = /*@wide*/Objects.requireNonNullElse(1, b ? 1 : 2L);
    String other = apply(number, "", /*@other*/Optional::orElse);
    Integer first = /*@first*/then("", s -> List.of(s), List::getFirst);
  }
}
//? diag type-mismatch wide
//? diag type-mismatch other
//? diag type-mismatch first
//? diag exact
