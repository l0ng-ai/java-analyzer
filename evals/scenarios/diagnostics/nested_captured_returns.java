import java.util.*;
import java.util.function.*;
import java.util.stream.*;

// What the return type of a generic call captures, as an argument of another generic call: javac resolves it first
class NestedCapturedReturns {
  static <T> List<? extends T> items(T x) { return null; }
  static <T> List<? extends T> none() { return null; }
  static <T> List<? super T> make(T x) { return null; }
  static <T> Map<T, ?> half(T x) { return null; }
  static <T> List<? extends List<T>> lists(T x) { return null; }
  static <T> Optional<? extends T> opt(T x) { return null; }
  static <T> List<T> copy(List<T> l) { return l; }
  static <T> List<T> wide(List<? extends T> l) { return null; }
  static <K, V> Map<K, V> map(Map<K, V> m) { return m; }
  static <T> T two(T t, List<? extends List<Object>> l) { return t; }
  static <T, K> Collector<T, ArrayList<T>, ? extends Map<K, T>> by(Function<? super T, ? extends K> f) { return null; }
  static <T> Collector<T, ?, ? extends List<T>> all() { return null; }
  static <A, B> Map<A, ? extends B> pair(Function<A, B> f) { return null; }
  static void plain(List<? extends List<Object>> l) { }
  static void use(List<String> l) { }
  void good() {
    List<String> a = copy(items(""));
    String b = wide(items("")).get(0);
    List<Object> c = wide(items(""));
    List<Object> d = copy(make(""));
    Map<Object, Object> e = map(half(""));
    Integer f = Optional.of(1).flatMap(x -> opt(x)).get();
    plain(lists(""));
    Map<Integer, Integer> g = Stream.of(1).collect(by(x -> x * 2));
    Map<Integer, List<Integer>> h = Stream.of(1).collect(Collectors.groupingBy(x -> x, all()));
    Map<String, Integer> i = map(pair(x -> x.length()));
  }
  void bad() {
    List<Integer> a = /*@equal*/copy(items(""));
    List<String> b = /*@empty*/copy(none());
    List<String> c = /*@lower*/copy(make(""));
    use/*@plain*/(make(""));
    two/*@generic*/("", lists(""));
    Map<Integer, String> d = /*@lambda*/Stream.of(1).collect(by(x -> x * 2));
  }
}
//? diag type-mismatch equal
//? diag type-mismatch empty
//? diag type-mismatch lower
//? diag argument-mismatch plain
//? diag argument-mismatch generic
//? diag type-mismatch lambda
//? diag exact
