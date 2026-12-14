class Main {
    int binary = /*@binary*/0b;
    long binaryLong = /*@binaryLong*/0BL;
    int trailing = /*@trailing*/1_;
    int hex = /*@hex*/0x_1;
    double fraction = /*@fraction*/1_.5;
    double exponent = /*@exponent*/1e_5;
    long suffix = /*@suffix*/1_L;
    String escape = "ok /*@escape*/\!";
    char escapedChar = '/*@escapedChar*/\q';
    char emoji = /*@emoji*/'😀';

    @SuppressWarnings("/*@annotation*/\c")
    String text() {
        return """
            line /*@textBlock*/\!
            """;
    }

    double large() {
        int sum = 0;
        for (int i = 0; i < 10; i++) {
            sum += i * 2;
            sum -= i / 3;
            sum ^= i << 1;
            sum |= i >> 2;
            System.out.println("sum is " + sum + " at " + i + " of the loop");
            System.out.println("this body is large enough to be analysed on its own");
            System.out.println("so the check also runs on separately cached bodies");
            System.out.println("one more line of padding to pass the size threshold");
        }
        return sum + /*@inLargeBody*/0x1_p1_;
    }
}
//? diag illegal-literal binary
//? diag illegal-literal binaryLong
//? diag illegal-literal trailing
//? diag illegal-literal hex
//? diag illegal-literal fraction
//? diag illegal-literal exponent
//? diag illegal-literal suffix
//? diag illegal-literal escape
//? diag illegal-literal escapedChar
//? diag illegal-literal emoji
//? diag illegal-literal annotation
//? diag illegal-literal textBlock
//? diag illegal-literal inLargeBody
//? diag exact
