//- /api/Library.java lib:api
package api;
import java.util.List;
public class Library<T> {
    public static void plain(List<String>... args) {}
    @SafeVarargs public static void safe(List<String>... args) {}
    public static void wildcard(List<?>... args) {}
    public final void generic(T... args) {}
    public Library(T... args) {}
}
//- /app/Main.java
package app;
import java.util.List;
import api.Library;
class Main {
    void run(List<String> one, List<String>[] array, Library<List<String>> typed, Library<String> plain) {
        Library./*@plain*/plain(one);
        Library.plain(array);
        Library.safe(one);
        Library.wildcard(one);
        typed./*@generic*/generic(one);
        plain.generic("x");
        new /*@constructor*/Library<List<String>>(one);
        new Library<String>("x");
    }
}
//? diag unchecked plain
//? diag unchecked generic
//? diag unchecked constructor
//? diag only unchecked
