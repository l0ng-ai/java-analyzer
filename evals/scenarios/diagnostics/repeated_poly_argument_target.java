import java.util.*;
class RepeatedPoly {
    static class Coder<T> {}
    static class KV<K,V> { static <K,V> KV<K,V> of(K k, V v) { return new KV<>(); } }
    static <K,V> Map<K,V> map(K k, V v, K l, V w) { return Map.of(k, v, l, w); }
    static void take(Map<String, KV<Coder<?>, List<?>>> values) {}
    void test(Coder<String> coder, List<String> strings, KV<Coder<String>, List<String>> fixed) {
        take(Map.of("a", KV.of(coder, strings), "b", KV.of(coder, strings)));
        take(map("a", KV.of(coder, strings), "b", KV.of(coder, strings)));
        take(Map.of("a", KV.of(coder, strings)));
        Map<String, KV<Coder<?>, List<?>>> a = Map.of("a", KV.of(coder, strings), "b", KV.of(coder, strings));
        Map<String, KV<Coder<?>, List<?>>> b = map("a", KV.of(coder, strings), "b", KV.of(coder, strings));
        take(/*@fixed1*/Map.of("a", KV.of(coder, strings), "b", fixed));
        take(/*@fixed2*/Map.of("a", fixed, "b", KV.of(coder, strings)));
        take(/*@explicit1*/Map.of("a", KV.of(coder, strings), "b", KV.<Coder<String>, List<String>>of(coder, strings)));
        take(/*@explicit2*/Map.of("a", KV.<Coder<String>, List<String>>of(coder, strings), "b", KV.of(coder, strings)));
        take(/*@invalid*/Map.of("a", KV.of(coder, strings), "b", "invalid"));
    }
}
//? diag type-mismatch fixed1
//? diag type-mismatch fixed2
//? diag type-mismatch explicit1
//? diag type-mismatch explicit2
//? diag type-mismatch invalid
//? diag exact
