import java.util.*;
import java.util.function.*;

// What the wildcards in the return type of a generic call capture is inferred with that call
class CapturedReturnInference {
  interface W { }
  interface M extends W { }
  interface Box<V> { }
  static <T> Box<? extends T> get(Class<T> c) { return null; }
  static <T extends W> T copy(T o, Box<T> d) { return null; }
  static <T> T open(Box<T> d) { return null; }
  static <T> void add(List<T> a, Box<T> d) { }
  static class Lim<S extends W> implements Box<S> { }
  static <B extends Box<? extends W>> void take(Supplier<B> s) { }
  static <B extends Box<W>> void exact(Supplier<B> s) { }
  <B extends Lim<?>> void good(M o, List<M> l, Supplier<B> s) {
    M a = copy(o, get(M.class));
    M b = open(get(M.class));
    add(l, get(M.class));
    take(s);
  }
  <B extends Lim<?>> void bad(W w, List<String> l, Supplier<B> s) {
    M a = copy/*@wide*/(w, get(M.class));
    String b = /*@open*/open(get(M.class));
    add/*@add*/(l, get(M.class));
    exact/*@exact*/(s);
  }
}
//? diag argument-mismatch wide
//? diag type-mismatch open
//? diag argument-mismatch add
//? diag argument-mismatch exact
//? diag exact
