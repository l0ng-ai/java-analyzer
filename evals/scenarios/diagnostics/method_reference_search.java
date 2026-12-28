// Which method a reference names is asked of the type as it is written, whatever its receiver looks like.
import java.lang.reflect.Method;
import java.util.*;
import java.util.function.*;

class MethodReferenceSearch {
    static class Builder<T extends Number> { void set(String s) { } T get() { return null; } }
    interface Members<M> { M[] of(Class<?> c); }
    interface Parser<V> { <T> void field(BiConsumer<V, T> c, Function<String, T> f); }

    static final Members<Method> METHODS = Class::getDeclaredMethods;
    static <P extends Comparable<? super P>> Comparator<P> natural() { return Comparable::compareTo; }
    static <T extends Map<?, ?>> ToIntFunction<T> size() { return Map::size; }
    static <T extends Builder<?>> void parse(Parser<T> p) {
        p.field(Builder::set, x -> x);
        p.field(Builder::set, (/*@argument*/Integer x) -> x);
    }

    static <T> T supply(Supplier<T> s) { return null; }
    static <T> T other(Predicate<T> p, Supplier<T> s) { return null; }
    static long next() { return 1; }
    static void receivers(long id) {
        long a = supply(new StringBuilder("x")::length);
        long b = other(Set.of(id)::contains, MethodReferenceSearch::next);
        String c = /*@receiver*/supply(new StringBuilder("x")::length);
    }

    static <T> List<T> wrap(T t) { return null; }
    static <T extends Comparable<? super T>> Set<T> wrap(T t) { return null; }
    static <S extends Comparable<? super S>> Set<S> overloaded(Optional<S> o) { return o.map(MethodReferenceSearch::wrap).get(); }
}
//? diag type-mismatch argument
//? diag type-mismatch receiver
//? diag exact
