import java.util.List;
class RawInheritedFields {
    static class Parent<T> {
        T item;
        T[] array;
        List<T> list;
        static List<String> names;
    }
    static class Child<T> extends Parent<String> {}
    static class Fixed extends Parent<String> {}
    static class RawChild extends Child {}
    void errors(Child raw, Fixed fixed, Child<Integer> typed, RawChild inherited) {
        String bad1 = /*@bad1*/raw.item;
        String[] bad2 = /*@bad2*/raw.array;
        String bad3 = /*@bad3*/raw.list.get(0);
        String bad4 = /*@bad4*/inherited.item;
        String ok1 = fixed.item;
        String ok2 = typed.item;
        String ok3 = Child.names.get(0);
        List<String> uncheckedOk = raw.list;
        Object ok4 = raw.item;
    }
    static class UseInherited extends Child {
        String getBad() { return /*@bad5*/item; }
        String[] arrayBad() { return /*@bad6*/array; }
    }
}
//? diag type-mismatch bad1
//? diag type-mismatch bad2
//? diag type-mismatch bad3
//? diag type-mismatch bad4
//? diag type-mismatch bad5
//? diag type-mismatch bad6
//? diag exact
