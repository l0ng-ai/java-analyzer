// 走不到的赋值不算重复赋值，新的一轮循环里声明的变量也还没有赋值（JLS §16）。
class X {
    void deadAssignment() {
        final int x;
        x = 1;
        if (false) {
            x = 2;
        }
        System.out.println(x);
    }

    void onceInLoop(int n) {
        while (n > 0) {
            do {
                final int x;
                x = n;
                break;
            } while (true);
        }
    }

    void laterGroup(int n) {
        switch (n) {
            case 1:
                final int x;
            case 2:
                x = 3;
                System.out.println(x);
        }
    }

    void yieldThroughFinally(int n) {
        final int x;
        if (switch (n) {
            case 1 -> {
                try {
                    yield true;
                } finally {
                    x = 1;
                }
            }
            default -> false;
        }) {
            x = 2;
        }
    }

    void localClass(boolean b) {
        class L {
            final int a;

            L() {
                if (b) {
                    a = 1;
                } else {
                    a = 2;
                }
            }
        }
        record R(int a) {
            R {
                a = Math.abs(a);
            }
        }
    }

    void nestedBeforeField() {
        class Outer {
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
    }

    void enumConstantBody() {
        enum Shape {
            ROUND {
                int twice = size * 2;
            };

            final int size;

            Shape() {
                size = 1;
            }
        }
    }
}
//? diag none
