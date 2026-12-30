//? level 21
class Base {
    Base(Object x) {}
    class ParentInner {}
}
class Main extends Base {
    class Inner {}
    static class Nested {}
    Main() { super(new Object() { Object x = new /*@field*/Inner(); }); }
    Main(int x) { super(new Object() { Object f() { return new /*@method*/Inner(); }}); }
    Main(char x) { super(new Object() {{ Object y = new /*@init*/Inner(); }}); }
    Main(long x) { super(new Object() { Object y = new /*@parent*/ParentInner(); }); }
    Main(boolean x) { super(new Object() { class Own {} Object y = new Own(); }); }
    Main(float x) { super(new Base(null) { Object y = new ParentInner(); }); }
    Main(Main other) { super(new Object() { Object y = other.new Inner(); }); }
    Main(short x) { super(new Object() { Object y = new Nested(); }); }
}
class Enclosing {
    class Other {}
    class Child extends Base {
        Child() { super(new Object() { Object y = new Other(); }); }
    }
}
//? diag constructor-prologue field
//? diag constructor-prologue method
//? diag constructor-prologue init
//? diag constructor-prologue parent
//? diag exact
