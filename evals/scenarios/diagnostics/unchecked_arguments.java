// An unchecked conversion of an argument erases the type of the call (JLS 15.12.2.6).
import java.util.*;
import java.util.function.*;

class UncheckedArguments {
    interface Coder<T> { }
    static class Window<T> { }
    static class ValueCoder<T> implements Coder<Window<T>> { }
    static class Builder<K, V> { Builder<K, V> put(K k, V v) { return this; } Map<K, V> build() { return null; } }
    @SuppressWarnings({"unchecked", "rawtypes"})
    static void put(ValueCoder<String> coder) {
        Map<String, Coder<Window<?>>> all = new Builder<String, Coder<Window<?>>>().put("a", (Coder) coder).put("b", coder).build();
        new Builder<String, Coder<Window<?>>>().put/*@not_raw*/("b", coder);
    }

    static class Source<T> { }
    static class Read<T> { }
    @SuppressWarnings("rawtypes")
    static class RawSource<T> extends Source { RawSource(List<T> l) { } }
    static <T> Read<T> from(Source<T> s) { return null; }
    static void nested(List<String> l, RawSource<String> known) {
        Read<Integer> a = from(new RawSource<>(l));
        Read<Integer> b = from(known);
        String c = /*@nested*/from(new RawSource<>(l));
        String d = /*@erased*/from(known);
    }

    static class Scale<O extends Number> { }
    static class IntScale<T> extends Scale<Integer> { IntScale(Object origin) { } static IntScale<?> none() { return null; } }
    static <T extends Scale<?>> T navigate(Supplier<T> to, Supplier<T> none) { return null; }
    static <T> T one(Supplier<T> s) { return null; }
    @SuppressWarnings({"unchecked", "rawtypes"})
    static <N extends Number> Scale<N> returned(Object origin) {
        Comparator<String> waits = one(() -> (x, y) -> x.length() - y.length());
        Function<String, Integer> reference = one(() -> String::length);
        Scale<N> typed = one(() -> /*@typed*/new IntScale<String>(origin));
        return navigate(() -> { origin.hashCode(); return new IntScale(origin); }, IntScale::none);
    }

    static <T> T either(T a, T b) { return a; }
    @SuppressWarnings({"unchecked", "rawtypes"})
    static Map<String, Object> joined(LinkedHashMap raw, boolean empty) {
        Map<String, Object> joined = either(raw, new HashMap<>());
        String s = /*@joined*/either(raw, new HashMap<String, String>()).get("a");
        return one(() -> { if (empty) { return Map.of(); } return raw; });
    }
}
//? diag argument-mismatch not_raw
//? diag type-mismatch nested
//? diag type-mismatch erased
//? diag type-mismatch typed
//? diag type-mismatch joined
//? diag exact
