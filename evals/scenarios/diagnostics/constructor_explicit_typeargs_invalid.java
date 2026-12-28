//? level 21
class Bound {
    <T extends Number> Bound(T value) {}
}
class Main extends Bound {
    Main() { <String>/*@bad_super*/super("text"); }
    Main(int i) { <String>/*@bad_this*/this("text"); }
    Main(long l) { <Integer,Long>/*@bad_arity*/super(1); }
    Main(char c) { <Integer>/*@bad_argument*/super("text"); }
    <T extends Number> Main(T value) { <T>super(value); }
}
//? diag argument-mismatch bad_super
//? diag argument-mismatch bad_this
//? diag argument-mismatch bad_arity
//? diag argument-mismatch bad_argument
//? diag exact
