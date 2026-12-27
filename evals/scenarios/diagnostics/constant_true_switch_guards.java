class Main {
    static final boolean YES = 1 + 1 == 2;
    int a(Object x) { return switch (x) { case String s when true -> 1; case /*@duplicate*/String s -> 2; default -> 3; }; }
    int b(Object x) { return switch (x) { case Object o when true -> 1; /*@default*/default -> 3; }; }
    int c(Object x) { return switch (x) { case String s when YES -> 1; case /*@named*/String s -> 2; default -> 3; }; }
    int d(Object x) { return switch (x) { case String s when /*@false_guard*/1 == 2 -> 1; default -> 2; }; }
}
//? diag dominated-case duplicate
//? diag dominated-case default
//? diag dominated-case named
//? diag invalid-case-label false_guard
