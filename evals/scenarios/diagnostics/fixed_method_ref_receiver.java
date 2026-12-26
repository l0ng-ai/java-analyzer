
import java.util.Optional;
import java.util.stream.Stream;
import java.util.function.Function;
class Mixed {
    int value() { return 1; }
    static int value(Integer x) { return 2; }
}
class Input<T> {
    <R> R use(Function<? super T, ? extends R> f) { return null; }
    <R> R exact(Function<T, R> f) { return null; }
    <R> R upper(Function<? extends T, R> f) { return null; }
    <R> R overloaded(Function<T, R> f) { return null; }
    <R> R overloaded(java.util.function.ToIntFunction<String> f) { return null; }
}
class Main {
    int bad1(Optional<Integer> x) { return x.map(/*@bad1*/String::length).orElse(0); }
    Stream<Integer> bad2(Stream<Integer> x) { return x.map(/*@bad2*/String::length); }
    Integer bad3(Input<Integer> x) { return x.use(/*@bad3*/CharSequence::length); }
    Integer bad4(Input<Integer> x) { return x.exact(/*@bad4*/String::length); }
    int good1(Optional<String> x) { return x.map(String::length).orElse(0); }
    Stream<Integer> good2(Stream<String> x) { return x.map(CharSequence::length); }
    int good3(Optional<Integer> x) { return x.map(Mixed::value).orElse(0); }
    int good4(Input<String> x) { return x.upper(String::length); }
    int good5(Input<Integer> x) { return x.overloaded(String::length); }
    int good6(Input<Integer> x) { return x.use(Object::hashCode); }
    int good7(Optional<String> x) { return x.map("abc"::indexOf).orElse(0); }
    static <T,R> R generic(Function<T,R> f) { return null; }
    int good8() { return generic(String::length); }
}

//? diag exact
//? diag type-mismatch bad1
//? diag type-mismatch bad2
//? diag type-mismatch bad3
//? diag type-mismatch bad4
