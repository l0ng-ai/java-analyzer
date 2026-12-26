// 初始化块里写错位置的 `super()` 不会再执行一遍初始化块。
class X {
    void m() {
        class L {
            final int a;

            {
                /*@local*/super();
                a = 1;
            }
        }
    }

    static class Member {
        final int a;

        {
            /*@member*/super();
            a = 1;
        }
    }

    Object anonymous() {
        return new Object() {
            final int a;

            {
                /*@anonymous*/super();
                a = 1;
            }
        };
    }
}
//? diag misplaced-constructor-call local
//? diag misplaced-constructor-call anonymous
//? diag misplaced-constructor-call member
//? diag exact
