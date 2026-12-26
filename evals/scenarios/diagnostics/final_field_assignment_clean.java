// 常量条件后面走不到的赋值不算重复赋值，不能正常结束的构造器不用赋值（JLS §16）。
class X {
    static final boolean STRICT = 1 < 2;
    static final int S;

    static {
        S = 1;
        if (S > 0) {
            if (STRICT) throw new IllegalStateException();
            S = 2;
        }
    }

    final int x;

    X() {
        throw new IllegalStateException();
    }

    X(int n) {
        if (n > 0) {
            x = n;
            return;
        }
        x = -n;
    }

    X(boolean b) {
        this(b ? 1 : 0);
    }

    record R(int a) {
        R {
            if (a < 0) throw new IllegalArgumentException();
        }

        R(String s) {
            this(s.length());
        }
    }

    static class Outer {
        class Inner {
            final int copy;

            Inner() {
                copy = value;
            }
        }

        final int value;

        Outer() {
            value = 1;
        }
    }

    enum Shape {
        ROUND {
            final int unit = 2;
            int twice = size * unit;
        };

        final int size;

        Shape() {
            size = 1;
        }
    }
}
//? diag none
