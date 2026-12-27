class Main {
    static final boolean YES = 1 + 1 == 2;
    static final Boolean BOXED = true;
    Main self() { return this; }
    int a(Object x) { return switch (x) { case Object o when true -> 1; }; }
    int b(Object x) { return switch (x) { case Object o when !false -> 1; }; }
    int c(Object x) { return switch (x) { case Object o when YES -> 1; }; }
    int d(Object x, boolean flag) { return switch(x) { case String s when true || flag -> 1; case String s -> 2; default -> 3; }; }
    int e(Object x, Main other) { return switch(x) { case String s when other.YES -> 1; case String s -> 2; default -> 3; }; }
    int f(Object x) { return switch(x) { case String s when self().YES -> 1; case String s -> 2; default -> 3; }; }
    int g(Object x) { return switch(x) { case String s when BOXED -> 1; case String s -> 2; default -> 3; }; }
}
//? diag none
