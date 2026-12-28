//? level 21
class Outer {
    class Inner {
        <T extends Number> Inner(T value) {}
    }
}
class Main extends Outer.Inner {
    Main(Outer outer) { outer.<String>/*@bad_bound*/super("text"); }
    Main(Outer outer, int n) { outer.<Integer,Long>/*@bad_count*/super(1); }
    Main(Outer outer, long n) { outer.<Integer>/*@bad_arg*/super("text"); }
}
//? diag argument-mismatch bad_bound
//? diag argument-mismatch bad_count
//? diag argument-mismatch bad_arg
//? diag exact
