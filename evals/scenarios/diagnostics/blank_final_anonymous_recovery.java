//? level 21
class LambdaMissing {
    final int f;
    LambdaMissing() {
        Object a = new Object() { Runnable r = () -> System.out.println(/*@lambda*/f); };
    /*@lambda_end*/}
}
class ConditionalMissing {
    final int f;
    ConditionalMissing(boolean b) {
        Object a = new Object() { { if (b) System.out.println(/*@conditional*/f); } };
    /*@conditional_end*/}
}
class StaticContextOnly {
    final int f;
    StaticContextOnly() { Object a = new Object() { static Object x = new Object() { int y = /*@static_context*/f; }; }; f = 1; }
}
class UnrelatedAssignment {
    final int f;
    UnrelatedAssignment() { Object a = new Object() { final int f; { f = 1; } }; /*@unrelated_end*/}
}
class LambdaUnrelatedAssignment {
    final int f;
    LambdaUnrelatedAssignment() {
        Object a = new Object() { Runnable r = () -> System.out.println(/*@lambda_unrelated*/f); int x; { x = 1; } };
    /*@lambda_unrelated_end*/}
}
//? diag uninitialized-variable lambda
//? diag uninitialized-final-field lambda_end
//? diag uninitialized-variable conditional
//? diag uninitialized-final-field conditional_end
//? diag static-context static_context
//? diag uninitialized-final-field unrelated_end
//? diag uninitialized-variable lambda_unrelated
//? diag uninitialized-final-field lambda_unrelated_end
//? diag exact
