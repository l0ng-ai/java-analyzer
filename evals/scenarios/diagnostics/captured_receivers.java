// Captured type variables keep what they are: receivers, lambda parameters and equal wildcards.
import java.util.*;
import java.util.function.*;

class CapturedReceivers {
    interface Named<N> { N next(); }
    interface Obj { interface Builder<O extends Obj, B extends Builder<O, B>> { B id(long i); } }
    interface Base extends Obj {
        interface Builder<O extends Base, B extends Builder<O, B>> extends Obj.Builder<O, B> { B stableId(long i); B name(String s); }
    }
    static <B extends Base.Builder<?, ?>> B build(B b) {
        b.id(1).stableId(0).name("r");
        b.id(1)./*@member*/missing();
        return b;
    }

    interface Node<N extends Node<N>> { }
    interface Plan extends Node<Plan> { }
    interface Unary<N extends Node<N>, C extends Node> { C child(); }
    interface UnaryPlan<C extends Plan> extends Plan, Unary<Plan, C> { }
    static <P extends UnaryPlan<?>> void child(P p) {
        Plan plan = p.child();
        String wrong = /*@bound*/p.child();
    }

    interface Ops<K, V> { }
    static Ops<?, ?> last(Map<Class<?>, ? extends Ops<?, ?>> t) {
        String wrong = /*@parameter*/t.values().stream().reduce((x, y) -> y).get();
        return t.values().stream().reduce((x, y) -> y).get();
    }
    static void replace(List<? extends Ops<?, ?>> l, Map<String, ? extends List<? extends Number>> m) {
        l.replaceAll(x -> x);
        m.computeIfPresent("", (k, v) -> v);
    }

    interface G<A> { }
    static class H<X> implements G<List<? extends X>> { }
    static <T> T pick(T a, T b) { return null; }
    static G<List<?>> same(G<List<?>> g, H<Object> h) { return pick(g, h); }
    static G<List<String>> differ(G<List<?>> g, H<Object> h) { return /*@equal*/pick(g, h); }
}
//? diag unresolved-method member
//? diag type-mismatch bound
//? diag type-mismatch parameter
//? diag type-mismatch equal
//? diag exact
