class Main {
    int distinct(String x) {
        return switch (x) {
            case ""+(char)0xd800 -> 1;
            case "\\ud800" -> 2;
            case ""+(char)0xd801 -> 3;
            default -> 0;
        };
    }

    int pair(String x) {
        return switch (x) {
            case ""+(char)0xd83d+(char)0xde00 -> 1;
            case /*@pairDup*/"😀" -> 2;
            default -> 0;
        };
    }

    int escaped(String x) {
        return switch (x) {
            case "\uD800" -> 1;
            case /*@escapedDup*/"\ud800" -> 2;
            default -> 0;
        };
    }

    int escapedPair(String x) {
        return switch (x) {
            case "\uD83D\uDE00" -> 1;
            case /*@escapedPairDup*/"😀" -> 2;
            default -> 0;
        };
    }
    int textBlock(String x) {
        return switch (x) {
            case """
                \uD800\
                """ -> 1;
            case /*@blockDup*/"\ud800" -> 2;
            default -> 0;
        };
    }
}
//? diag duplicate-case-label blockDup
//? diag duplicate-case-label pairDup
//? diag duplicate-case-label escapedDup
//? diag duplicate-case-label escapedPairDup
//? diag only duplicate-case-label
//? diag exact
