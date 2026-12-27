class Main {
    int combinedFirst(Object x) {
        return switch (x) {
            case null, default -> 0;
            /*@second*/default -> 1;
        };
    }

    int bothCombined(Object x) {
        return switch (x) {
            case null, default -> 0;
            case /*@nullDup*/null, /*@defaultDup*/default -> 1;
        };
    }

    int valid(Object x) {
        return switch (x) {
            case String s -> 1;
            case null, default -> 0;
        };
    }
}
//? diag duplicate-case-label second
//? diag duplicate-case-label nullDup
//? diag duplicate-case-label defaultDup
//? diag only duplicate-case-label
//? diag exact
