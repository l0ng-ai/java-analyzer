//? level 21
class Base { <T> Base(T value) {} Base() {} }
class Main extends Base {
    Main() { if (true) /*@if*/<String>super("text"); }
    Main(int i) { Runnable r = () -> /*@lambda*/<String>this("text"); }
    <T> Main(T value) { super(); }
}
//? diag misplaced-constructor-call if
//? diag misplaced-constructor-call lambda
