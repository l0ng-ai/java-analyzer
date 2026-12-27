class Main {
    static final String TEXT = """
        x""";

    int octalLoop() {
        while (010 == 8) {
        }
    }

    int comparisonLoop() {
        for (; 1 < 2; ) {
        }
    }

    int finalLocalLoop() {
        final boolean on = 1 + 1 == 2;
        do {
        } while (on);
    }

    int hexadecimalFloat() {
        int x;
        if (0x1p3 == 8) x = 1;
        return x;
    }

    int textBlock() {
        int x;
        if (TEXT == "x") x = 1;
        return x;
    }

    int smallestDouble() {
        int x;
        if ("" + Double.MIN_VALUE == "4.9E-324") x = 1;
        return x;
    }

    int interfaceField() {
        interface Switches {
            boolean ON = true;
        }
        int x;
        if (Switches.ON) x = 1;
        return x;
    }

    void falseLocal(boolean b) {
        final boolean off = false;
        int x;
        if (b && off) System.out.println(x);
    }

    final boolean enabled = true;
    final boolean run = this.enabled;

    void fieldThroughThis() {
        while (run) {
        }
        return;
    }

    int convertedBranch() {
        int x;
        if ((true ? 1 : 1.0) / 2 == 0.5) x = 1;
        return x;
    }

    int wideSpace(String s) {
        switch (s) {
            case "foo": return 1;
            case """
                foo """: return 2;
            default: return 3;
        }
    }

    // 不是常量表达式：循环能结束
    void boxed() {
        final Boolean on = true;
        while (on) {
        }
        System.out.println();
    }
}
//? diag none
