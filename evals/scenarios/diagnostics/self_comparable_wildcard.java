// A type variable that is comparable to itself is still known when it is captured from a wildcard.
//- /SelfComparableWildcard.java
import java.util.*;

class SelfComparableWildcard {
  static class Range<T extends Comparable<T>> {
    T min() { return null; }
    List<T> all() { return null; }
    int compare(T other) { return 0; }
  }
  Comparable<?> least(Range<?> range) { return range.min(); }
  String wrong(Range<?> range) { return /*@min*/range.min(); }
  void add(Range<?> range) { range.all()./*@add*/add("a"); }
  int compare(Range<?> range) { return range./*@compare*/compare("a"); }
}
//? diag type-mismatch min
//? diag argument-mismatch add
//? diag argument-mismatch compare
//? diag exact
