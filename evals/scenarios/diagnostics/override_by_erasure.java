import java.util.*;
import java.util.function.*;

// A signature that is the erasure of the inherited one overrides it (JLS 8.4.2): only the override is a member
class OverrideByErasure {
  interface F<T> { }
  interface S<A> {
    S<A> values(Collection<? extends F<A>> c);
    S<A> one(A a);
    <R> S<R> as(F<R> r);
  }
  static class I<A, B> implements S<A> {
    @Override public I values(Collection c) { return this; }
    @Override public I one(Object a) { return this; }
    @Override public I as(F r) { return this; }
    I a(F... x) { return values(Arrays.asList(x)); }
    I b(List<F<A>> x) { return values(x); }
  }
  static class J extends I<String, String> { }
  void m(I<String, String> i, J j, List<F<String>> l, F<Integer> f) {
    I a = i.values(l);
    I b = i.one("");
    I c = j.as(f);
    I d = j.one("");
    Function<String, I> e = i::one;
    S<String> s = i;
    S<String> g = s.values(l);
    I h = /*@interface*/s.values(l);
  }
}
//? diag type-mismatch interface
//? diag exact
