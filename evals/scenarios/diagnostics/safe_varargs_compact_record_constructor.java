//- /Compact.java
record Good<T>(T... items) { @SafeVarargs public Good {} }
record GoodPrimitives(int... items) { @SafeVarargs public GoodPrimitives {} }
record GoodLate<T>(T... items) { @java.lang.SafeVarargs GoodLate {} }
record Bad<T>(T[] items) { /*@bad4*/@SafeVarargs public Bad {} }
record BadFixed(int value) { /*@bad5*/@SafeVarargs public BadFixed {} }
record BadNonCanonical<T>(T... items) { /*@bad6*/@SafeVarargs public BadNonCanonical() { this((T[]) null); } }
record Explicit<T>(T... items) { @SafeVarargs public Explicit(T... items) { this.items = items; } }
class Ordinary { /*@bad8*/@SafeVarargs Ordinary() {} }
//? diag invalid-annotation bad4
//? diag invalid-annotation bad5
//? diag invalid-annotation bad6
//? diag invalid-annotation bad8
//? diag exact
