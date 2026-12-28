// What an unresolved type passes through is unknown too; nothing is reported on it.
import java.util.*;
import java.util.function.*;
import /*@import*/missing.Thing;
class UnknownThroughCalls {
  static <A, R> R apply(A a, Function<A, R> f) { return f.apply(a); }
  static <I> I id(I i) { return i; }
  void m(Thing thing, String s) {
    id(id(thing)).foo();
    id(apply(s, x -> thing.convert(x))).foo();
    Optional.of(apply(s, x -> thing.convert(x))).map(z -> z.bar());
    Collections.max(thing.list(), Comparator.comparing(x -> x.size())).size();
    var sorted = thing.list().stream().sorted(Comparator.comparing(x -> x.id)).toList();
    id(id(s))./*@known*/foo();
  }
  static abstract class Fluent<SELF extends Fluent<SELF, E>, E> { SELF as(String s) { return null; } SELF contains(E e) { return null; } }
  static <E> Fluent<?, E> that(Collection<? extends E> c) { return null; }
  void captured(Set<Thing> things, Thing thing, Fluent<?, List<Thing>> lists, Fluent<?, String> known) {
    that(things).as("").contains(thing).as("");
    lists.as("").as("");
    known.as("")./*@fluent*/foo();
  }
}
//? diag unresolved-import import
//? diag unresolved-method known
//? diag unresolved-method fluent
//? diag exact
