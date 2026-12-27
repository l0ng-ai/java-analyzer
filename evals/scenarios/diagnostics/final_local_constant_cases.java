class Main {
    int duplicate(int x) {
        final int first = 1;
        final int second = first + 1;
        return switch (x) {
            case second -> 1;
            case /*@dupe*/2 -> 2;
            default -> 0;
        };
    }

    int boxed(int x) {
        final Integer value = 1;
        return switch (x) {
            case /*@boxed*/value -> 1;
            default -> 0;
        };
    }

    int runtime(int x) {
        final int value = Integer.parseInt("1");
        final int next = value + 1;
        return switch (x) {
            case /*@runtime*/next -> 1;
            default -> 0;
        };
    }

    int valid(String x) {
        final String value = "a";
        final String next = value + "b";
        return switch (x) {
            case next -> 1;
            case "a" -> 2;
            default -> 0;
        };
    }
}
//? diag duplicate-case-label dupe
//? diag non-constant-case-label boxed
//? diag non-constant-case-label runtime
//? diag only duplicate-case-label non-constant-case-label
//? diag exact
