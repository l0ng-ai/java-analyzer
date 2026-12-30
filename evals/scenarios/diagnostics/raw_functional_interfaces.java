import java.io.IOException;
import java.util.*;
import java.util.function.*;

interface Fn<T> { List<String> run(T t); }
interface Sub<T> extends Fn<T> { }
interface Taker<T> { void take(List<String> names, T t); }
interface Bounded<T extends Number> { Set<T> make(T t); }
interface Generic<T> { <U extends Number> List<U> convert(U u); }
interface Thrower<T, E extends IOException> { List<String> run(T t) throws E; }
interface GenericThrower<T> { <E extends IOException> List<String> run(T t) throws E; }
interface Plain { List<String> names(); }
interface OverPlain<T> extends Plain { }

class Holder<T> {
    void add(Fn fn) { }
    void add(Runnable r) { }
}

interface Ints { List<Integer> run(Object o); }
class Overloads<T> {
    String add(Fn fn) { return null; }
    int add(Ints ints) { return 0; }
}

class Main {
    static ArrayList<Integer> ints(Object o) { return null; }
    static ArrayList<Integer> noArgs() { return null; }
    static Set<String> set(Object o) { return null; }
    static void takeInts(List<Integer> ints, Object o) { }
    static List<Integer> io(Object o) throws IOException { return null; }
    static List<String> any(Object o) throws Exception { return null; }
    static List add(List list, String s) { return list; }
    static List merge(List a, List b) { return a; }
    static void over(Fn fn) { }
    static void over(Supplier<String> s) { }

    // 原始类型的函数类型是擦除后的函数类型
    void erased(Holder<String> holder) {
        Fn lambda = t -> new ArrayList<Integer>();
        Fn block = t -> { return new ArrayList<Integer>(); };
        Fn ref = Main::ints;
        Sub inherited = t -> new ArrayList<Integer>();
        Object cast = (Fn) t -> new ArrayList<Integer>();
        Taker implicit = (names, t) -> { List<Integer> n = names; };
        Taker explicit = (List names, Object t) -> { };
        Taker takerRef = Main::takeInts;
        Bounded bounded = n -> { int i = n.intValue(); return new HashSet<String>(); };
        List<Fn> list = List.of(t -> new ArrayList<Integer>(), Main::ints);
        over(t -> new ArrayList<Integer>());
        over(Main::ints);
        holder.add(t -> new ArrayList<Integer>());
        // 擦除后不再是泛型方法，可以用 lambda 实现
        Generic generic = u -> { int i = u.intValue(); return new ArrayList<String>(); };
        Thrower thrower = t -> io(t);
        GenericThrower genericThrower = t -> io(t);
    }

    // `List<Integer>` 是 `List` 的子类型，反过来要未经检查的转换：`Ints` 更具体
    void mostSpecific(Overloads raw, Overloads<String> typed) {
        int a = raw.add((Object o) -> new ArrayList<Integer>());
        int b = typed.add((Object o) -> new ArrayList<Integer>());
        int c = raw.add(Main::ints);
        int d = typed.add(Main::ints);
    }

    // `U` 先由 `new ArrayList()` 定成原始的 `ArrayList`，再由方法引用的返回类型放宽成 `List`
    List widened(List<String> strings) {
        return strings.stream().reduce(new ArrayList(), Main::add, Main::merge);
    }

    void errors() {
        Fn lambda = t -> /*@raw_lambda*/new HashSet<String>();
        Fn ref = /*@raw_ref*/Main::set;
        Fn param = /*@raw_param*/(String s) -> null;
        Fn<Object> typed = t -> /*@typed_lambda*/new ArrayList<Integer>();
        Fn<?> wildcard = t -> /*@wildcard_lambda*/new ArrayList<Integer>();
        Fn<Object> typedRef = /*@typed_ref*/Main::ints;
        // 从非泛型接口继承来的方法不擦除
        OverPlain plain = () -> /*@plain_lambda*/new ArrayList<Integer>();
        OverPlain plainRef = /*@plain_ref*/Main::noArgs;
        Generic<String> generic = /*@generic*/u -> null;
        Thrower thrower = t -> /*@raw_throws*/any(t);
        GenericThrower genericThrower = t -> /*@generic_throws*/any(t);
    }
}
//? diag type-mismatch raw_lambda
//? diag type-mismatch raw_ref
//? diag type-mismatch raw_param
//? diag type-mismatch typed_lambda
//? diag type-mismatch wildcard_lambda
//? diag type-mismatch typed_ref
//? diag type-mismatch plain_lambda
//? diag type-mismatch plain_ref
//? diag type-mismatch generic
//? diag unhandled-exception raw_throws
//? diag unhandled-exception generic_throws
//? diag exact
