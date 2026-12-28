// Which parameterization `List::size` names comes from the function type, once that is known (JLS 15.13.1).
//- /RawReceiverReferences.java
import java.util.*;
import java.util.function.*;
import java.util.stream.*;

interface RawReceiverReferences<T> {
  static <T> RawReceiverReferences<T> empty() { return null; }
  RawReceiverReferences<T> prepend(T value);
  <U> U fold(U zero, BiFunction<? super U, ? super T, ? extends U> step);
  static <A, B> B convert(A value, Function<A, B> f) { return null; }

  default RawReceiverReferences<T> reverse(boolean same) {
    return same ? this : fold(empty(), RawReceiverReferences::prepend);
  }
  static void valid(RawReceiverReferences<Character> letters, List<String> names, Stream<String> stream) {
    RawReceiverReferences<Character> all = letters.fold(RawReceiverReferences.empty(), RawReceiverReferences::prepend);
    String first = convert(names, List::getFirst);
    Collection<String> collected = stream.collect(ArrayList::new, List::add, List::addAll);
  }
  default void invalid(List<Integer> numbers, List<String> names) {
    RawReceiverReferences<Integer> all = fold(RawReceiverReferences.empty(), /*@prepend*/RawReceiverReferences::prepend);
    Integer first = /*@first*/convert(names, List::getFirst);
    long wide = /*@wide*/convert(numbers, List::getFirst);
  }
}
//? diag type-mismatch prepend
//? diag type-mismatch first
//? diag type-mismatch wide
//? diag exact
