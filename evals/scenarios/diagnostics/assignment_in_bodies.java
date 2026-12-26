// 方法体里的局部变量，和体里声明的类的 final 字段（JLS §16）。
class X {
    int skippedInitializer(int n) {
        switch (n) {
            case 1:
                int x = 1;
                break;
            case 2:
                return /*@skipped*/x;
        }
        return 0;
    }

    void loopHeader(int n) {
        for (int a; n > 0; ) {
            int b = /*@header*/a;
        }
    }

    void afterDeadAssignment() {
        final int x;
        if (false) {
            x = 1;
        }
        /*@after_dead*/x = 2;
    }

    void localClass() {
        class L {
            final int a;

            L() {
                a = 1;
                /*@local_twice*/a = 2;
            }
        }
    }

    void localStatic() {
        class L {
            static final int K;

            static {
                K = 1;
            }

            {
                /*@local_static*/K = 2;
            }
        }
    }

    Object anonymous() {
        return new Object() {
            final int /*@anonymous*/x;
        };
    }

    void localRecord() {
        record R(int a) {
            R {
                System.out.println(this./*@component*/a);
            }
        }
    }
}
//? diag uninitialized-variable skipped
//? diag uninitialized-variable header
//? diag assign-to-final after_dead
//? diag assign-to-final local_twice
//? diag assign-to-final local_static
//? diag uninitialized-final-field anonymous
//? diag uninitialized-variable component
//? diag exact
