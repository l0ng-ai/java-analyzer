import java.math.BigDecimal;
import java.math.BigInteger;

class Main {
    void run(char character, Character boxed, long wide, Long boxedWide,
             BigInteger integer, BigDecimal decimal, int small) {
        String.format(/*@badSuffix*/"%tq", wide);
        String.format(/*@badIndex*/"%2147483648$s", "x");
        String.format("%d", /*@charDecimal*/character);
        String.format("%x", /*@charHex*/boxed);
        String.format("%f", /*@charFloat*/character);
        String.format("%c", /*@longChar*/wide);
        String.format("%C", /*@boxedLongChar*/boxedWide);
        String.format("%c", /*@bigIntChar*/integer);
        String.format("%a", /*@hexFloat*/decimal);
        String.format("%tY", /*@intDate*/small);
        String.format("%tY", /*@stringDate*/"text");

        String.format("%c", character);
        String.format("%c", 65);
        String.format("%d", integer);
        String.format("%f", decimal);
        String.format("%a", 1.0);
        String.format("%tQ", wide);
        String.format("%tY", (Object) null);
    }
}
//? diag malformed-format-string badSuffix
//? diag malformed-format-string badIndex
//? diag malformed-format-string charDecimal
//? diag malformed-format-string charHex
//? diag malformed-format-string charFloat
//? diag malformed-format-string longChar
//? diag malformed-format-string boxedLongChar
//? diag malformed-format-string bigIntChar
//? diag malformed-format-string hexFloat
//? diag malformed-format-string intDate
//? diag malformed-format-string stringDate
//? diag only malformed-format-string
//? diag none
