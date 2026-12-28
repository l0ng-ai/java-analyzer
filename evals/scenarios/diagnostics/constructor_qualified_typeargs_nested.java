//? level 21
class Outer {
    class Inner {
        <T extends Number> Inner(T value) {}
    }
}
class Main extends Outer.Inner {
    Main(Outer outer) { if (true) /*@nested_if*/outer.<Integer>super(1); }
    Main(Outer outer, int n) { Runnable r = () -> /*@nested_lambda*/outer.<Integer>super(1); }
}
//? diag misplaced-constructor-call nested_if
//? diag misplaced-constructor-call nested_lambda
