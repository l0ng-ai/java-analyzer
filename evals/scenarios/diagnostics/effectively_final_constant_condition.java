// 体里有常量条件时，捕获的局部变量照样检查；走不到的赋值不影响 effectively final（JLS §4.12.4）。
class X {
    static final boolean DEBUG = false;

    void reassigned() {
        int x = 0;
        x = 1;
        if (DEBUG) System.out.println();
        Runnable r = () -> System.out.println(/*@reassigned*/x);
    }

    void inTry(String s) {
        int x;
        try {
            x = Integer.parseInt(s);
            x = 2;
        } finally {
            System.out.println();
        }
        Runnable r = () -> System.out.println(/*@in_try*/x);
    }

    void unassignedResource(boolean b) throws Exception {
        java.io.Reader r;
        if (b) r = new java.io.StringReader("a");
        if (b) r = new java.io.StringReader("b");
        try (/*@unassigned*/r) {}
    }

    void anonymousInitializer() {
        int x;
        Object o = new Object() {{ /*@in_initializer*/x = 1; }};
    }

    // 在类的方法里赋值只在赋值的地方报，x 仍然是 effectively final
    void inMethod() {
        int x = 0;
        Object o = new Object() { void set() { /*@in_method*/x = 1; } };
        Runnable r = () -> System.out.println(x);
    }

    void deadAssignment() {
        int x;
        x = 1;
        if (DEBUG) x = 2;
        Runnable r = () -> System.out.println(x);
    }
}
//? diag not-effectively-final reassigned
//? diag not-effectively-final in_try
//? diag uninitialized-variable unassigned
//? diag not-effectively-final in_initializer
//? diag not-effectively-final in_method
//? diag exact
