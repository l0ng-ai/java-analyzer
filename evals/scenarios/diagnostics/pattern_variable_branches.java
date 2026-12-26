import java.io.Closeable;
import java.util.concurrent.Callable;

// The field `t` or the pattern variable `t`: which one a name means after an `if` depends on whether its
// branch can complete normally (JLS 6.3.2.2, 14.22). So does whether a lambda body returns a value (15.27.2).
class PatternBranches {
    Number t;

    record Box(Object value) {}

    void nestedIf(boolean a, Object o) {
        if (a) if (!(o instanceof String t)) return;
        t.intValue();
    }

    void doWhile(boolean a, Object o) {
        if (!(o instanceof String t)) { do { } while (a); }
        t.intValue();
    }

    void endlessDoWhile(Object o) {
        if (!(o instanceof String t)) { do { } while (true); }
        t.length();
    }

    void literalCondition(Object o) {
        if (!(o instanceof String t)) { while (1 < 2) { } }
        t.length();
    }

    void tryReturns(Object o) {
        if (!(o instanceof String t)) { try { return; } finally { } }
        t.length();
    }

    void catchCompletes(Object o) {
        if (!(o instanceof String t)) { try { return; } catch (RuntimeException e) { } }
        t.intValue();
    }

    void finallyReturns(Object o) {
        if (!(o instanceof String t)) { try { } finally { return; } }
        t.length();
    }

    void labelLeft(boolean a, Object o) {
        if (!(o instanceof String t)) { out: { if (a) break out; return; } }
        t.intValue();
    }

    void labeledReturn(Object o) {
        if (!(o instanceof String t)) out: { return; }
        t.length();
    }

    void labeledIf(Object o) {
        out: if (!(o instanceof String t)) return;
        t.length();
    }

    void switchLeft(int n, Object o) {
        if (!(o instanceof String t)) { switch (n) { case 1: return; default: break; } }
        t.intValue();
    }

    int guard(Object o) {
        return switch (o) {
            case Box b when b.value() instanceof String t -> t.length();
            case Box b when !(b.value() instanceof String t) -> t.intValue();
            default -> t.intValue();
        };
    }

    int caseGroup(int n, Object o) {
        switch (n) {
            case 1:
                if (!(o instanceof String t)) return 0;
                return t.length();
            default:
                return t.intValue();
        }
    }

    void wrongMembers(boolean a, Object o, Object box) {
        if (a) if (!(o instanceof String t)) return;
        t./*@field*/length();
        switch (box) {
            case Box b when b.value() instanceof String t -> t./*@variable*/intValue();
            default -> { }
        }
    }

    void lambdaBodies(int n) {
        Callable<String> closed = () -> { try { return "a"; } finally { hashCode(); } };
        Callable<String> all = () -> { switch (n) { case 1: return "x"; default: return "y"; } };
        Callable<String> caught = () -> /*@caught*/{ try { return "a"; } catch (RuntimeException e) { } };
        Callable<String> left = () -> /*@left*/{ switch (n) { case 1: return "x"; default: break; } };
        Callable<String> repeated = () -> /*@repeated*/{ do { if (n > 1) return "x"; } while (n > 0); };
    }

    void outOfScope(boolean a, Object o) {
        if (a) if (!(o instanceof Closeable c)) return;
        /*@gone*/c.hashCode();
    }
}
//? diag unresolved-method field
//? diag unresolved-method variable
//? diag unresolved-name gone
//? diag type-mismatch caught
//? diag type-mismatch left
//? diag type-mismatch repeated
//? diag exact
