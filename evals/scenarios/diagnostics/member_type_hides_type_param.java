import java.util.List;

class Holder<T> {
    static class T { int size; }
    static T first = new T();
    T second;
    static T create(T from) { T copy = new T(); copy.size = from.size; return copy; }
    int cast(Object value) { return ((T) value).size + (value instanceof T other ? other.size : 0); }
    Class<?> type = T.class;
    // the type parameter of a method hides both
    static <T> T same(T value) { return value; }
    String text = same("");
    class Inner { T held = first; int size = held.size; }
}

class Constants<T> { enum T { ONE } static T one = T.ONE; int ordinal() { return one.ordinal(); } }

record Pair<T>(T left, List<T> rest) {
    static class T { int size; }
    public Pair(T left, List<T> rest) { this.left = left; this.rest = rest; }
    public T left() { return left; }
    int size() { return left.size + rest.get(0).size; }
}

// an inherited member type does not hide the type parameter, nor does a top-level class named Box$T
class Parent { static class T { int size; } }
class Child<T> extends Parent { T same(T value) { return value; } static /*@inherited*/T wrong; }
class Box$T { }
class Box<T> { T same(T value) { return value; } static /*@dollar*/T wrong; }

class Key<X> { }
class Track$Key { }
record Track(Key<String> key) { }

// the header of a class does not see its member types
class Items<T> extends java.util.ArrayList<T> { static class T { } }

// it sees those of the class around it, declared or inherited, before that class's type parameters...
class Near<T> { static class T { int size; } class Header extends java.util.ArrayList<T> { } }
class NearChild<T> extends Parent { class Header extends java.util.ArrayList<T> { } }
// ...but the type parameters of the classes further out come first
class Far<T> {
    static class T { int size; }
    class Middle {
        class Header extends java.util.ArrayList<T> { }
        interface Static extends java.util.List</*@farHeader*/T> { }
    }
}

class Uses {
    String child = new Child<String>().same("");
    String box = new Box<String>().same("");
    String item = new Items<String>().get(0);
    int near = new Near<String>().new Header().get(0).size;
    int nearChild = new NearChild<String>().new Header().get(0).size;
    String far = new Far<String>().new Middle().new Header().get(0);
    int size = new Pair<String>(new Pair.T(), List.of()).left().size;

    void local() {
        class Local<T> { static class T { int size; } T held = new T(); int size = held.size; }
        record Point<T>(T x) { static class T { int size; } int size() { return x.size; } }
    }

    Object anonymous = new Object() {
        class InAnonymous<T> { static class T { int size; } T held = new T(); int size = held.size; }
    };
}

enum Kind { ONE { class InConstant<T> { static class T { int size; } T held = new T(); int size = held.size; } } }

// An inner class of a generic class still needs the instance
class Rack<K> {
    class K { }
    K held;
    static /*@innerField*/K wrong;
    static void method() { /*@innerLocal*/K local = null; }
    static Object qualified(Rack<String> rack) { return rack.new K(); }
    static abstract class Shelf implements java.util.List<K> { /*@innerNested*/K item; }
    record Slot(/*@innerComponent*/K item) { }
}
//? diag static-context innerField
//? diag static-context innerLocal
//? diag static-context innerNested
//? diag static-context innerComponent
//? diag static-context inherited
//? diag static-context farHeader
//? diag static-context dollar
//? diag exact
