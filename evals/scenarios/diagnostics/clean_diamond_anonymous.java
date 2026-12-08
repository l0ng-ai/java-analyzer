import java.util.Comparator;
import java.util.Iterator;
import java.util.function.Function;

class Main {
    void m() {
        Comparator<String> ok = new Comparator<>() {
            public int compare(String a, String b) { return a.length() - b.length(); }
        };
        Iterator<String> it = new Iterator<>() {
            public boolean hasNext() { return false; }
            public String next() { return ""; }
        };
        Function<String, Integer> f = new Function<>() {
            public Integer apply(String s) { return s.length(); }
        };
        System.out.println(ok.compare("a", "b") + f.apply("x") + (it.hasNext() ? 1 : 0));
    }
}
//? diag none
