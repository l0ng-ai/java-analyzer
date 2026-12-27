class Main {
    static final char LETTER = 'a';

    int primitive(int x) {
        return switch (x) {
            case LETTER -> 1;
            case /*@intdup*/97 -> 2;
            default -> 0;
        };
    }

    int boxed(Character x) {
        return switch (x) {
            case 97, /*@chardup*/'a' -> 1;
            default -> 0;
        };
    }

    int byteRange(Byte x) {
        return switch (x) {
            case (char)127 -> 1;
            case /*@bytedup*/127 -> 2;
            default -> 0;
        };
    }

    int boundary(char x) {
        return switch (x) {
            case 65535 -> 1;
            case /*@maxdup*/(char)65535 -> 2;
            default -> 0;
        };
    }

    int valid(int x) {
        return switch (x) {
            case -1 -> 1;
            case (char)65535 -> 2;
            default -> 0;
        };
    }
}
//? diag duplicate-case-label intdup
//? diag duplicate-case-label chardup
//? diag duplicate-case-label bytedup
//? diag duplicate-case-label maxdup
//? diag only duplicate-case-label
//? diag exact
