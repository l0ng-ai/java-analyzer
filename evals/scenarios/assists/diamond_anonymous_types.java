import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;

/**
 * An anonymous class has no name: its superclass is written, with the type arguments the diamond stands for.
 */
class Names {
    void local() {
        var /*@l*/items = new ArrayList<>(List.of("a")) {};
        var /*@w*/written = new ArrayList<String>() {};
        var /*@o*/order = new Comparator<>() {
            public int compare(Object a, Object b) {
                return 0;
            }
        };
        var /*@m*/more = new ArrayList<>(List.of("a")) {
            int count;
        };
        more.count = items.size() + written.size() + order.hashCode();
    }

    void extract(List<String> names) {
        names.sort(/*@c1*/new Comparator<>() {
            public int compare(String a, String b) {
                return 0;
            }
        }/*@c2*/);
    }

    void create() {
        Comparator<String> order = new Comparator<>() {
            public int compare(String a, String b) {
                return /*@h*/helper(this, a);
            }
        };
    }
}
//? assist create_method h ; has "helper(Comparator<String> "
//? assist replace_var_with_type l ; has "ArrayList<String> items = "
//? assist replace_var_with_type w ; has "ArrayList<String> written = "
//? assist replace_var_with_type o ; has "Comparator<Object> order = "
//? noassist replace_var_with_type m
//? assist extract_variable c1 c2 ; has "Comparator<String> "
