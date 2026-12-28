// Overloads whose parameter types do not resolve are still different methods.
//- /UnresolvedParameterOverloads.java
import java.util.*;
import missing./*@one*/First;
import missing./*@two*/Second;

class UnresolvedParameterOverloads {
    static void tidy(First first) { }
    static Second tidy(Second second) { return second; }
    static <T> List<T> check(T actual) { return null; }
    static List<String> check(String actual) { return null; }
    static void calls(Second second) {
        check(tidy(second)).get(0);
        var tidied = tidy(second);
        tidied.anything();
    }
}
//? diag unresolved-import one
//? diag unresolved-import two
//? diag exact
