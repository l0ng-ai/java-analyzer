//? level 21
class MissingNested {
    final int f;
    MissingNested() { class Local { Local() { this(1); } Local(int x) {} } /*@missing_nested*/}
}
class MissingLambda {
    final int f;
    MissingLambda() {
        Runnable r = () -> { class Local { Local() { this(1); } Local(int x) {} } };
    /*@missing_lambda*/}
}
class MissingAnonymous {
    final int f;
    MissingAnonymous() {
        Object a = new Object() { void m() { class Local { Local() { this(1); } Local(int x) {} } } };
    /*@missing_anon*/}
}
class MissingSuper {
    final int f;
    MissingSuper() { super(); class Local { Local() { this(1); } Local(int x) {} } /*@missing_super*/}
}
class Outer { class Base {} }
class MissingQualifiedSuper extends Outer.Base {
    final int f;
    MissingQualifiedSuper(Outer o) { o.super(); class Local { Local() { this(1); } Local(int x) {} } /*@missing_qualified*/}
}
class DuplicateInitializer {
    final int f;
    { f = 1; }
    DuplicateInitializer() { class Local { Local() { this(1); } Local(int x) {} } /*@duplicate_initializer*/f = 2; }
}
class DuplicateDirect {
    final int f;
    DuplicateDirect() { this(1); class Local { Local() { this(1); } Local(int x) {} } /*@duplicate_direct*/f = 2; }
    DuplicateDirect(int x) { f = x; }
}
//? diag uninitialized-final-field missing_nested
//? diag uninitialized-final-field missing_lambda
//? diag uninitialized-final-field missing_anon
//? diag uninitialized-final-field missing_super
//? diag uninitialized-final-field missing_qualified
//? diag assign-to-final duplicate_initializer
//? diag assign-to-final duplicate_direct
//? diag exact
