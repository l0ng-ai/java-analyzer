class Main {
    static final int VALUE = 1;
    static final Main INSTANCE = new Main();
    static final int BAD = INSTANCE.VALUE;
    static final int INDIRECT = BAD + 1;

    @interface N { int value(); }

    @N(/*@annotation*/INSTANCE.VALUE)
    void invalidAnnotation() {}

    @N(/*@indirectAnnotation*/INDIRECT)
    void invalidIndirectAnnotation() {}

    @N(Main.VALUE)
    void validAnnotation() {}

    int invalid(Main receiver, int x) {
        return switch (x) {
            case /*@object*/receiver.VALUE -> 1;
            case 1 -> 2;
            default -> 0;
        };
    }

    int indirect(int x) {
        return switch (x) {
            case /*@indirect*/INDIRECT -> 1;
            default -> 0;
        };
    }

    int valid(int x) {
        return switch (x) {
            case Main.VALUE -> 1;
            default -> 0;
        };
    }
}
//? diag invalid-annotation annotation
//? diag invalid-annotation indirectAnnotation
//? diag non-constant-case-label object
//? diag non-constant-case-label indirect
//? diag only invalid-annotation non-constant-case-label
//? diag exact
