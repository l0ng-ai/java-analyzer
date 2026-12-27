import java.util.List;
import java.util.Map;
import java.util.stream.Stream;
import java.util.stream.Collectors;
class RawInvocationResult {
    static class Box<T> {
        T get() { return null; }
        T[] array() { return null; }
        <R> R identity(R value) { return value; }
        static <R> R staticIdentity(R value) { return value; }
    }
    static class Fixed extends Box<String> {}
    static class GenericChild<T> extends Box<String> {}
    static class RawBase extends Box {}
    static class Mono { <R> R id(R value) { return value; } }
    static class GenericMono<T> extends Mono {}
    void inherited(GenericChild raw, Fixed fixed, RawBase rawBase, GenericMono mono) {
        String bad = /*@bad10*/raw.get();
        String[] badArray = /*@bad11*/raw.array();
        String inheritedRaw = /*@bad12*/rawBase.get();
        String ok = fixed.get();
        String fromNonGenericAncestor = mono.id("x");
        String fromStatic = GenericChild.staticIdentity("x");
    }
    void text(String value) {}
    void array(String[] value) {}
    void accept(Object value) {}
    void f(Box raw, Box<String> typed, List list, Stream stream) {
        String a = /*@bad1*/raw.get();
        String b = /*@bad2*/raw.identity("x");
        String[] c = /*@bad3*/raw.array();
        String d = /*@bad4*/list.get(0);
        String e = /*@bad5*/stream.collect(Collectors.joining());
        Map<Integer,List<String>> groups = /*@bad6*/list.stream().collect(Collectors.groupingBy(String::length));
        /*@bad7*/text(raw.get());
        /*@bad8*/text(raw.identity("x"));
        /*@bad9*/array(raw.array());
        Object ok1 = raw.get();
        Object[] ok2 = raw.array();
        String ok3 = typed.identity("x");
        String ok4 = Box.staticIdentity("x");
        String ok5 = (String) stream.collect(Collectors.joining());
        accept(raw.get());
    }
}
//? diag type-mismatch bad1
//? diag type-mismatch bad2
//? diag type-mismatch bad3
//? diag type-mismatch bad4
//? diag type-mismatch bad5
//? diag type-mismatch bad6
//? diag argument-mismatch bad7
//? diag argument-mismatch bad8
//? diag argument-mismatch bad9
//? diag type-mismatch bad10
//? diag type-mismatch bad11
//? diag type-mismatch bad12
//? diag exact
