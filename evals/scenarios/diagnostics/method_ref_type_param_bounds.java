// Which overload a method reference names when the overloads differ in the bounds of their type
// parameters (JLS 15.13.1, 18.5.4), and a constant a lambda returns for a narrower type (5.2, 15.27.3).
import java.util.function.*;
class MethodRefBounds {
  static class OA<T> {} static abstract class TA<S, T> {} static class IA<E> {}
  static <T> OA<T> that(T t) { return null; }
  static <T extends Throwable> TA<?, T> that(T t) { return null; }
  static <E> IA<E> that(Iterable<? extends E> t) { return null; }
  static <T extends Comparable<? super T>> String cmp(T t) { return null; }
  static <T> Integer cmp(T t) { return null; }
  record F<T, A>(Class<T> c, Function<T, A> f) {}
  record G<T, A>(Function<T, A> f) {}
  F<Throwable, TA<?, Throwable>> a = new F<>(Throwable.class, MethodRefBounds::that);
  F<Throwable, TA<?, Throwable>> a2 = new F<Throwable, TA<?, Throwable>>(Throwable.class, MethodRefBounds::that);
  F<Object, OA<Object>> a3 = new F<>(Object.class, MethodRefBounds::that);
  G<Throwable, TA<?, Throwable>> a4 = new G<Throwable, TA<?, Throwable>>(MethodRefBounds::that);
  Function<Throwable, TA<?, Throwable>> c = MethodRefBounds::that;
  static void take(Function<Throwable, TA<?, Throwable>> f) {}
  static <Q> Q ap(Function<String, Q> f) { return null; }
  static <Q> Q ao(Function<Object, Q> f) { return null; }
  static <Q> Q ai(IntFunction<Q> f) { return null; }
  void m() { take(MethodRefBounds::that); MethodRefBounds.<TA<?, Throwable>>gen(MethodRefBounds::that); ap(MethodRefBounds::cmp).length(); ao(MethodRefBounds::cmp).intValue(); ai(MethodRefBounds::cmp).length(); }
  static <Q> void gen(Function<Throwable, Q> f) {}
  interface B<X extends Byte>{X get();}
  interface C{char get();}
  void pick(B<?> f){} void pick(Runnable r){}
  void pb(B<Byte> f){} void one(B<?> f){} void ch(C c){} <X> X sup(Supplier<X> s, X x) { return x; }
  void t(int n){pick(()->1); pb(()->1); one(() -> 1); ch(() -> 97); ch(() -> { return 'a' + 1; }); }
  void bad(int n){ pb(() -> /*@range*/1000); ch(() -> /*@loss*/n); one(() -> /*@boxed*/n); }
}
//? diag type-mismatch loss
//? diag type-mismatch range
//? diag type-mismatch boxed
//? diag exact
