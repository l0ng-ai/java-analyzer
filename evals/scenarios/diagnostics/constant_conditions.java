class Main {
    final boolean on = true;

    int afterOctalLoop() {
        while (010 == 8) {
        }
        /*@after_octal*/return 1;
    }

    int afterLocalLoop() {
        final boolean always = 1 < 2;
        while (always) {
        }
        /*@after_local*/return 1;
    }

    void falseBody() {
        while (1 > 2) /*@false_body*/{
        }
    }

    int divisionByZero() {
        int x;
        if (1 / 0 == 0) x = 1;
        return /*@division*/x;
    }

    int throughThis() {
        int x;
        if (this.on) x = 1;
        return /*@through_this*/x;
    }

    int boxed() {
        final Boolean always = true;
        int x;
        if (always) x = 1;
        return /*@boxed*/x;
    }

    static boolean debug;
    final boolean trace = debug;
    final boolean copied = this.on;

    int fieldFromVariable() {
        int x;
        if (trace) x = 1;
        return /*@field*/x;
    }

    int fieldThroughThis() {
        do {
        } while (copied);
    /*@no_return*/}

    int classLiterals(boolean b) {
        int x;
        Class<?> c = b ? String.class : Integer.class;
        return /*@classes*/x;
    }
}
//? diag unreachable-code after_octal
//? diag unreachable-code after_local
//? diag unreachable-code false_body
//? diag uninitialized-variable division
//? diag uninitialized-variable through_this
//? diag uninitialized-variable boxed
//? diag uninitialized-variable field
//? diag missing-return no_return
//? diag uninitialized-variable classes
