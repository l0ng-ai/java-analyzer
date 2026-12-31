class MissingParent extends /*@missing*/UnknownBase {}
class IncompleteWildcardBounds {
    static class Numeric<T extends Number> {}
    static class Uncertain<T extends MissingParent> {}
    Numeric<? extends MissingParent> maybeUpper;
    Numeric<? super MissingParent> maybeLower;
    Uncertain<? extends String> maybeDeclaredBound;
}
class IncompleteBoundsWithWildcards<V extends /*@missingbound*/UnknownBound> {
    static class Sorted<T extends Comparable<? super T>> {}
    static class Pair<A, B extends java.util.List<? extends A>> {}
    Sorted<MissingParent> maybeSorted;
    Sorted<V> maybeVariable;
    Pair<Number, java.util.List<MissingParent>> maybeElement;
    Pair<MissingParent, java.util.List<String>> maybeOther;
}
//? diag unresolved-type missing
//? diag unresolved-type missingbound
//? diag exact
//? diag only type-arg-out-of-bounds
