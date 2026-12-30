import java.util.function.Supplier;

// A pattern variable of a `for` condition is in scope after the loop when the condition has to be false there
// (JLS 6.3.2.5). Pattern variables with one name can be declared in the same block, each with its own scope.
class PatternNames {
    String n = "";

    enum State { ON, OFF }
    record A(int x) {}
    record B(String y) {}

    int afterFor(Object o) {
        for (; !(o instanceof Integer /*@loop*/n); ) { o = 2; }
        return /*@after*/n + 1;
    }

    int afterLabeledFor(Object o) {
        again:
        for (int i = 0; !(o instanceof A(var x)); i++) { if (i > 3) continue again; o = new A(i); }
        int i = x;
        return i;
    }

    Supplier<Integer> inLambda(Object o) {
        for (; !(o instanceof Integer n); ) o = 2;
        for (; !(o instanceof A a); ) o = new A(n);
        return () -> n + a.x();
    }

    int leftByBreak(Object o) {
        for (; !(o instanceof Integer n); ) { if (o == null) break; o = 2; }
        return n.length();
    }

    int matchedInBody(Object o) {
        for (; o instanceof Integer n; ) { o = "" + n; }
        Integer n = 1;
        return n + 1;
    }

    int nestedReturn(Object o, Object p) {
        if (!(o instanceof A /*@outer*/n)) return p instanceof B /*@inner*/n ? /*@useInner*/n.y().length() : 0;
        return /*@useOuter*/n.x();
    }

    int nestedConditional(Object o, Object p) {
        return !(o instanceof A n) ? (p instanceof B n ? n.y().length() : 0) : n.x();
    }

    int nestedThrow(Object o, Object p) {
        if (!(o instanceof A n)) throw new IllegalArgumentException(p instanceof B n ? n.y() : "");
        return n.x();
    }

    int nestedLoop(Object o, Object p) {
        for (; !(o instanceof A n); ) o = p instanceof B n ? n.y() : new A(1);
        return n.x();
    }

    int undecided(Object o, Object p, State state) {
        if (!(o instanceof A n)) { switch (state) { case ON: return 1; case OFF: return 2; } }
        if (p instanceof B n) return n.y().length();
        return n.length();
    }

    int undecidedLoop(Object o, Object p) {
        if (!(o instanceof A n)) for (; 1 < 2; ) if (p instanceof B n) return n.y().length();
        return n.x();
    }

    void anonymousField(Object o) {
        new Object() {
            boolean matches = o instanceof A n && n.x() > 0;
            String n = "";
            int size() { return n.length(); }
        }.size();
    }

    void wrong(Object o, Object p) {
        for (; !(o instanceof A a); ) { break; }
        /*@broken*/a.x();
        for (; !(o instanceof A b); ) { }
        int /*@taken*/b = 1;
        if (!(o instanceof A c)) throw new IllegalArgumentException(p instanceof B c ? c.y() : "");
        c./*@member*/y();
        int /*@hidden*/c = 1;
    }
}
//? def after -> loop
//? refs outer = useOuter
//? refs inner = useInner
//? diag unresolved-name broken
//? diag duplicate-variable taken
//? diag unresolved-method member
//? diag duplicate-variable hidden
//? diag exact
