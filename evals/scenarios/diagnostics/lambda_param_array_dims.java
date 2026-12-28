import java.util.List;
import java.util.function.BiFunction;
import java.util.function.Consumer;
import java.util.function.Function;

class LambdaDims {
    interface Join { String join(String... parts); }
    interface Pick { int pick(int index, String[] parts); }

    static <T, R> R apply(Function<T, R> function, T value) { return function.apply(value); }
    static <T> Consumer<T> consumer(Consumer<T> consumer) { return consumer; }

    void valid(List<String[]> rows) {
        Function<String[], Integer> length = (String parts[]) -> parts.length;
        Function<String[], String> first = (final String parts[]) -> { for (String p : parts) p.trim(); return parts[0].trim(); };
        Join join = (String... parts) -> parts[0].concat(parts[1]);
        Pick pick = (int index, String... parts) -> parts[index].length();
        BiFunction<int[][], Integer, int[]> row = (int[] table[], Integer i) -> table[i];
        int size = apply((String parts[]) -> parts.length, new String[0]);
        consumer((int numbers[]) -> { int n = numbers[0]; }).accept(new int[1]);
        rows.sort((String a[], String b[]) -> a[0].compareTo(b[0]));
    }

    static class Item { void own() { } }
    static class Base<T> { static class Item { } }

    void sameNames() {
        // the local class is declared after the lambda
        Consumer<Item> before = (Item item) -> item.own();
        class Item { }
        new Base<>() {{
            Consumer<Base.Item[]> a = (Item items[]) -> { };
            Consumer<Base.Item[]> b = (Item... items) -> { };
            Consumer<LambdaDims.Item[]> c = /*@inherited_item*/(Item items[]) -> { };
        }};
    }

    void invalid() {
        Function<String, Integer> f = /*@param_type*/(String parts[]) -> parts.length;
        Function<String[], Integer> g = (String parts[]) -> parts./*@array_member*/size;
        Join join = (String... parts) -> parts./*@array_method*/trim();
    }
}
//? diag type-mismatch inherited_item
//? diag type-mismatch param_type
//? diag unresolved-field array_member
//? diag unresolved-method array_method
//? diag exact
