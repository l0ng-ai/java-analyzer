class Main {
    static class R implements AutoCloseable { public void close() {} }
    void parenthesized() {
        R r = new R();
        /*@paren*/try { (r) = new R(); } finally { r.close(); }
    }
    void nestedParens() {
        R r = new R();
        /*@nested*/try { ((r)) = new R(); } finally { r.close(); }
    }
    void escapedWrite() {
        R r = new R();
        /*@write*/try { \u0072 = new R(); } finally { r.close(); }
    }
    void escapedLater() {
        R r = new R();
        /*@later*/try { System.out.println(r); } finally { r.close(); }
        \u0072.close();
    }
    void escapedCapturedLater() {
        R r = new R();
        /*@capture*/try { System.out.println(r); } finally { r.close(); }
        Runnable x = () -> \u0072.close();
        x.run();
    }
    void ordinary() {
        R r = new R();
        /*@ordinary*/try { System.out.println(r); } finally { r.close(); }
    }
    void otherWrite() {
        R other = new R();
        R r = new R();
        /*@other*/try { (\u006fther) = new R(); System.out.println(r); }
        finally { r.close(); }
        other.close();
    }
}
//? diag try-with-resources ordinary
//? diag try-with-resources other
//? diag only try-with-resources
//? noassist fix_redundancy paren
//? noassist fix_redundancy nested
//? noassist fix_redundancy write
//? noassist fix_redundancy later
//? noassist fix_redundancy capture
//? assist fix_redundancy ordinary ; has "try (R r = new R()) { System.out.println(r); }"
//? assist fix_redundancy other ; has "try (R r = new R()) { (\\u006fther) = new R(); System.out.println(r); }"
