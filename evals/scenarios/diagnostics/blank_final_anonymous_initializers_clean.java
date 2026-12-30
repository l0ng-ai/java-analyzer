//? level 21
class Valid {
    final int f;
    Valid() {
        class Local {
            int x = f;
            Local() { System.out.println(f); }
            Runnable r = () -> System.out.println(f);
            { System.out.println(f); }
        }
        new Local();
        Object first = new Object() { int method() { return f; } };
        Object second = new Object() { int x = Valid.this.f; };
        Object third = new Object() { int f = 1; int x = f; };
        Object fourth = new Object() { Object m() { return new Object() { int x = f; }; } };
        Object fifth = new Valid(1) { int m() { return f; } };
        Object sixth = new Object() { Runnable m() { return () -> System.out.println(f); } };
        f = 1;
        Object seventh = new Object() { int x = f; };
    }
    Valid(int i) { f = i; }
}
class ArgumentAssignment {
    final int f;
    ArgumentAssignment() { Object a = new Parent(f = 1) { int x = f; }; }
}
class Parent { Parent(int x) {} }
class StaticValid {
    static final int f;
    static { Object a = new Object() { static int x = StaticValid.f; }; f = 1; }
}
class StaticArgumentAssignment {
    static final int f;
    static { Object a = new Parent(f = 1) { static int x = f; }; }
}
//? diag none
