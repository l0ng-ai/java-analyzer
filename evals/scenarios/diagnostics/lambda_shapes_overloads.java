import java.util.Collection;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.function.BiFunction;
import java.util.function.Function;
import java.util.function.Predicate;
import java.util.function.Supplier;

class LambdaShapesOverloads {
    interface Handler { void run(); }
    interface Route<T> { void run(T router); }
    interface Resolver { String[] resolve(String name) throws Exception; }

    static class Hosts {
        Hosts(Collection<String> names, long seed) { }
        Hosts(Collection<String> names, Resolver resolver) { }
    }

    static <T, R> Callable<R> andThen(Callable<T> first, Function<T, R> next) { return null; }
    static <T, R> Callable<R> andThen(Callable<T> first, BiFunction<T, Throwable, R> next) { return null; }

    static void match(String path, Handler handler) { }
    static void match(String path, Route<String> route) { }
    static void match(String... paths) { }

    static void limit(int size) { }
    static void limit(BiFunction<Integer, String, Boolean> until) { }

    static boolean flag;

    Predicate<String> arity = (/*@arity*/(a, b) -> true);
    Supplier<Integer> value = (() -> /*@noValue*/{ });
    Supplier<Integer> branches = flag ? () -> 1 : (() -> /*@partial*/{ if (flag) return 1; });

    void wrong(Callable<String> first, List<String> names) {
        /*@neither*/andThen(first, (result, failure) -> {
            if (failure != null) {
                return "failed";
            }
        });
        /*@mixed*/andThen(first, (result, failure) -> {
            if (failure != null) {
                return;
            }
            return result;
        });
        /*@varargs*/match("/admin", (a, b) -> flag = true);
        /*@primitive*/limit((index, name) -> "x");
        new /*@constructor*/Hosts(names, (a, b) -> new String[0]);
        new /*@constructorValue*/Hosts(names, name -> 1);
    }

    void right(Callable<String> first, List<String> names) {
        andThen(first, (result, failure) -> {
            if (failure != null) {
                return "failed";
            }
            return result;
        });
        andThen(first, (result, failure) -> { throw new IllegalStateException(failure); });
        andThen(first, (result, failure) -> { while (true) { flag = !flag; } });
        andThen(first, result -> {
            Runnable nested = () -> { return; };
            Object object = new Object() { void f() { return; } };
            return result;
        });
        match("/admin", () -> flag = true);
        match("/admin", router -> flag = true);
        match("/admin", "/user");
        limit((index, name) -> index > 1);
        limit(((index, name) -> { return true; }));
        new Hosts(names, name -> new String[] { name });
        new Hosts(names, name -> { throw new Exception(name); });
        Runnable run = (() -> flag = true);
        Object cast = (Runnable) (() -> { });
    }
}
//? diag type-mismatch arity
//? diag type-mismatch noValue
//? diag type-mismatch partial
//? diag argument-mismatch neither
//? diag argument-mismatch mixed
//? diag argument-mismatch varargs
//? diag argument-mismatch primitive
//? diag argument-mismatch constructor
//? diag argument-mismatch constructorValue
//? diag exact
