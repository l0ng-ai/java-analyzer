class Main {
    void same() { class L {} class /*@same*/L {} }
    void nested() { class L {} { record /*@nested*/L(int x) {} } }
    void lambda() { class L {} Runnable r = () -> { enum /*@lambda*/L {} }; }
    void colon(int i) { switch (i) { case 0: class L {} class /*@colon*/L {} break; default: break; } }
    void colonNested(int i) { switch (i) { case 0: class L {} { class /*@colon_nested*/L {} } break; default: break; } }
    void arrow(int i) { switch (i) { case 0 -> { class L {} class /*@arrow*/L {} } default -> {} } }
    void tryBlock() { class L {} try { class /*@try*/L {} } finally {} }
    void sibling() { { class L {} } { class L {} } }
    void after() { { class L {} } class L {} }
    void lambdaSibling() { Runnable a = () -> { class L {} }; Runnable b = () -> { class L {} }; }
    void boundary() { class L {} class Other { class L {} void f() { class L {} } } }
    void anonBoundary() { class L {} Object o = new Object() { class L {} void f() { class L {} } }; }
    void separateCases(int i) { switch (i) { case 0: class L {} break; default: class L {} } }
    void caseScope(int i) { switch (i) { case 0: class L {} break; default: { class L {} } } class L {} }
    void arrowSeparate(int i) { switch (i) { case 0 -> { class L {} } default -> { class L {} } } }
    <L> void typeParameter() { class L {} }
    { class L {} }
    { class L {} }
}
//? diag duplicate-class same
//? diag duplicate-class nested
//? diag duplicate-class lambda
//? diag duplicate-class colon
//? diag duplicate-class colon_nested
//? diag duplicate-class arrow
//? diag duplicate-class try
//? diag only duplicate-class
