class Main {
    int binary = 0b1_0;
    long binaryLong = 0B1L;
    int hex = 0x1_F;
    long hexLong = 0x1_dL;
    int doubled = 1__2;
    int octal = 0_7;
    double fraction = 1.5_0e1_0;
    double exponent = 1e-1_0;
    double leadingDot = .5;
    double trailingDot = 1.;
    float hexFloat = 0x1.8p1_0f;
    double suffix = 1_0d;
    int _1 = 1;
    String escapes = "\b\t\n\f\r\"\'\\\0\377\s";
    String backslash = "\\!";
    String unicode = "\u0041\\u0041";
    char quote = '\'';
    char unicodeChar = '\u00e9';
    char accented = 'é';
    String emoji = "😀";
    // "\!" 1_
    String text = """
        one \
        line \s
        """;
}
//? diag none
