import java.util.List;
import java.util.function.Supplier;
class G<T> {
    public T value;
    public T[] array;
    public T get() { return value; }
    public void take(T t) {}
    public <U> U id(U x) { return x; }
    public static List<String> names;
}
class Fixed extends G<String> {
    public List<String> fixed() { return null; }
    public <U> U bridgeId(U x) { return x; }
    public String own;
}
class Raw<T> extends Fixed {}
class RawChild extends Raw {
    String badSimple() { return /*@simple*/value; }
    void goodSimple() { value = 1; take(1); }
}
class Main {
    void f(Raw r, Raw<Integer> typed, Fixed fixed, RawChild child) {
        String bad = /*@ret*/r.get();
        String badField = /*@field*/r.value;
        String[] badArray = /*@array*/r.array;
        String badId = /*@method*/r.id("x");
        r.take(123);
        r.value = 123;
        Object v = r.get();
        Object[] a = r.array;
        String goodFixed = r.fixed().get(0);
        String goodBridge = r.bridgeId("x");
        String goodOwn = r.own;
        String goodStatic = r.names.get(0);
        String goodTyped = typed.get();
        String goodPlain = fixed.get();
        String badChild = /*@child*/child.get();
        Object childGood = child.get();
        G<Integer> unchecked = r;
        Supplier<Object> goodRef = r::get;
        Supplier<String> badRef = /*@ref*/r::get;
    }
}
interface I<T> { T apply(T t); }
interface IFixed extends I<String> {}
interface IRaw<T> extends IFixed {}
class LambdaControl {
    IRaw raw = x -> 123;
    IRaw<Integer> typed = x -> x;
}
//? diag type-mismatch simple
//? diag type-mismatch ret
//? diag type-mismatch field
//? diag type-mismatch array
//? diag type-mismatch method
//? diag type-mismatch child
//? diag type-mismatch ref
//? diag exact
