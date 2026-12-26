// 成员类的 final 字段和记录的组件（JLS §8.3.1.2、§16.9）。
class X {
    static class EarlyReturn {
        final int x;

        EarlyReturn(boolean b) {
            if (b) /*@early*/return;
            x = 1;
        }
    }

    enum E {
        A;
        static final int S;

        static {
            int copy = /*@enum_read*/S;
            S = 1;
        }
    }

    record Twice(int a) {
        Twice(int a) {
            this.a = a;
            this./*@twice*/a = 2;
        }
    }

    record Compact(int a) {
        Compact {
            System.out.println(this./*@compact*/a);
        }
    }

    record Blank(int a) {
        static final int /*@blank*/S;
    }

    static class DeclaredLast {
        DeclaredLast(java.util.Iterator<String> it) {
            do {
                /*@in_loop*/last = it.next();
            } while (it.hasNext());
        }

        final String last;
    }
}
//? diag uninitialized-final-field early
//? diag uninitialized-variable enum_read
//? diag assign-to-final twice
//? diag uninitialized-variable compact
//? diag uninitialized-final-field blank
//? diag assign-to-final in_loop
//? diag exact
