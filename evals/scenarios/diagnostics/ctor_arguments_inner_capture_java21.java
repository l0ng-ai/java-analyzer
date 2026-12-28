//? level 21
class Base { Base(Object x) {} }
class Main extends Base {
    class Inner {}
    static class Nested {}
    record NestedRecord() {}
    Main() { super(new /*@a*/Inner()); }
    Main(int x) { this(new /*@b*/Inner()); }
    Main(Object x) { super(x); }
    Main(Main other) { super(other.new /*@d*/Inner()); }
    Main(boolean x) { super(new /*@e*/Nested()); }
    Main(float x) { super(new /*@record*/NestedRecord()); }
    Main(double x) { super((java.util.function.Supplier<Inner>) () -> new /*@f*/Inner()); }
    Main(char x) { super(new Object() { class Own {} Object o = new /*@g*/Own(); }); }
    Main(byte x) { super(null); Object o = new /*@h*/Inner(); }
}
class Outer {
    class Other {}
    class Child extends Base { Child() { super(new /*@i*/Other()); } }
}
//? diag constructor-prologue a
//? diag constructor-prologue b
//? diag constructor-prologue f
//? diag exact
