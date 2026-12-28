// A raw type among the arguments is a type like any other: what it is not compatible with is reported.
// Only a parameterization of its own class can take it (JLS 5.1.9).
import java.util.*;
import java.util.function.*;
import java.util.stream.*;
class RawArgumentConflicts {
  static class Box<X> {
    X x;
    X get() { return x; }
    <Q> Q as(Q q) { return q; }
  }
  static class Exp<U> {
    static <U> Exp<U> lookup(Class<U> c) { return null; }
    static <U> Exp<U> of(U u) { return null; }
    static <U> Exp<U> from(Supplier<? extends U> s) { return null; }
    static <T, K> Exp<K> key(T t, Function<? super T, ? extends K> f) { return null; }
    static <T, V, K> Exp<K> both(T t, V v, BiFunction<? super T, ? super V, ? extends K> f) { return null; }
  }
  static Box rawBox() { return null; }

  void classLiterals() {
    Exp<Box> same = Exp.lookup(Box.class);
    Exp<BitSet> no = /*@literal*/Exp.lookup(Box.class);
    List<Class<?>> any = List.of(Box.class, String.class);
    List<Class<? extends List>> lists = List.of(ArrayList.class, LinkedList.class);
    List<Class<? extends BitSet>> sets = /*@bounded*/List.of(Box.class);
  }

  void values(Box raw, List list, Box[] boxes, List<Box> of) {
    Exp<Box> same = Exp.of(raw);
    Exp<BitSet> variable = /*@variable*/Exp.of(raw);
    Exp<BitSet> returned = /*@returned*/Exp.of(rawBox());
    Exp<BitSet> created = /*@created*/Exp.of(new Box());
    Exp<BitSet> array = /*@array*/Exp.of(boxes);
    List<BitSet> copy = /*@diamond*/new ArrayList<>(of);
    List<BitSet> unchecked = new ArrayList<>(list);
    Box<String> converted = Objects.requireNonNull(raw);
  }

  // a member of a raw type has the erasure of its type (JLS 4.8)
  void members(Box raw, List list) {
    Exp<Object> same = Exp.of(raw.x);
    Exp<BitSet> field = /*@field*/Exp.of(raw.x);
    Exp<BitSet> method = /*@method*/Exp.of(raw.get());
    Exp<BitSet> generic = /*@generic*/Exp.of(raw.as(""));
    List<BitSet> element = /*@element*/List.of(list.get(0));
  }

  // a raw type before :: stands for the parameterization that the first parameter has (JLS 15.13.1)
  void references(Stream<Map.Entry<Integer, String>> s, Map.Entry<? extends Number, ?> w, Box<Integer> b) {
    Map<Integer, String> same = s.collect(Collectors.toMap(Map.Entry::getKey, Map.Entry::getValue));
    Map<String, Integer> swapped = /*@swapped*/s.collect(Collectors.toMap(Map.Entry::getKey, Map.Entry::getValue));
    Map<BitSet, Long> grouped = /*@grouped*/s.collect(Collectors.groupingBy(Map.Entry::getValue, Collectors.counting()));
    Exp<Number> bound = Exp.key(w, Map.Entry::getKey);
    Exp<BitSet> wildcard = /*@wildcard*/Exp.key(w, Map.Entry::getKey);
    Exp<Number> up = Exp.both(b, 1, Box::as);
    Exp<BitSet> as = /*@as*/Exp.both(b, 1, Box::as);
    Exp<BitSet> returned = /*@supplied*/Exp.from(RawArgumentConflicts::rawBox);
    Exp<Box<String>> diamond = Exp.from(Box::new);
    Exp<BitSet> constructed = /*@constructed*/Exp.from(Box::new);
  }
}
//? diag type-mismatch literal
//? diag type-mismatch bounded
//? diag type-mismatch variable
//? diag type-mismatch returned
//? diag type-mismatch created
//? diag type-mismatch array
//? diag type-mismatch diamond
//? diag type-mismatch field
//? diag type-mismatch method
//? diag type-mismatch generic
//? diag type-mismatch element
//? diag type-mismatch swapped
//? diag type-mismatch grouped
//? diag type-mismatch wildcard
//? diag type-mismatch as
//? diag type-mismatch supplied
//? diag type-mismatch constructed
//? diag exact
