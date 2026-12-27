//- /a/Counter.java
package a;
class Counter {
    int /*@value*/value;
    int ordinary() { return /*@plain*/value; }
}
//- /a/Use.java
package a;
class Use {
    int a(Counter c) { return c./*@escape1*/\u0076alue; }
    int b(Counter c) { return c./*@escape2*/\u0076\u0061lue; }
    int c(Counter c) { return c./*@escape3*/\uuuu0076alue; }
}
//- /a/Private.java
package a;
class Private {
    private int /*@privateField*/\u0066ield;
    int get() { return /*@privateEscaped*/\u0066ield; }
    String text() { return "\u0066ield"; }
}
//? def escape1 -> value
//? def escape2 -> value
//? def escape3 -> value
//? refs value = plain escape1 escape2 escape3
//? def privateEscaped -> privateField
//? refs privateField = privateEscaped
//? rename value renamed ; has "int renamed;" ; has "return c.renamed;" ; lacks "u0076alue" ; lacks "u0061lue" ; lacks "uuuu0076alue"
//? diag none
