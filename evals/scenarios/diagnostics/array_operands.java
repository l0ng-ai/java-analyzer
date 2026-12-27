// An array never unboxes, is no Throwable or AutoCloseable, and compares only with what it casts to
// (JLS 5.5, 14.18, 14.20.3, 15.21.3).
//- /src/A.java
class A {
    void operators(int[] n, String[] s, boolean[] b) {
        int i = /*@minus*/n - 1;
        i = /*@negated*/-n;
        /*@incr*/n++;
        /*@compound*/n += 1;
        boolean c = /*@less*/n < 2;
        c = /*@not*/!b;
        c = /*@and*/b && true;
        c = /*@number*/n == 1;
        i = n[/*@index*/n];
        if (/*@cond*/b) {}
    }

    void statements(Exception[] e, AutoCloseable[] a) {
        try (/*@resource*/a) {}
        switch (e) { case /*@label*/1: break; default: }
        throw /*@thrown*/e;
    }

    void compared(String[] x, String[][] y, Number[] n, int[][] i, String z) {
        if (/*@depth*/x == y) {}
        if (/*@primitive*/n == i) {}
    }
}
//- /src/Ok.java
import java.io.Serializable;

class Ok {
    <T> T[] all(T... t) { return t; }

    void valid(int[] n, String[] s, Boolean[] b, Exception[] e, AutoCloseable[] a) throws Exception {
        String text = "" + n + s;
        text += n;
        text += s;
        int i = n[0] - n.length;
        n[0]++;
        n[i] += 1;
        if (b[0] && !b[1] || n != null) {}
        for (String one : s) {}
        for (int one : all(1, 2)) {}
        try (AutoCloseable c = a[0]) {}
        if (e.length > 1) throw e[0];
        throw all(e)[0];
    }

    void compared(Object[] o, Cloneable[] c, Serializable[] s, String[][] y, int[][] i, Object x, Cloneable z) {
        if (o == y || c == y || s == y || o == i || c == i || s == i || x == i || z == i) {}
        switch (o) { case String[] q: break; default: }
    }
}
//? diag bad-operand minus
//? diag bad-operand negated
//? diag bad-operand incr
//? diag bad-operand compound
//? diag bad-operand less
//? diag bad-operand not
//? diag bad-operand and
//? diag bad-operand number
//? diag type-mismatch index
//? diag type-mismatch cond
//? diag type-mismatch resource
//? diag incompatible-case-label label
//? diag type-mismatch thrown
//? diag bad-operand depth
//? diag bad-operand primitive
//? diag exact
