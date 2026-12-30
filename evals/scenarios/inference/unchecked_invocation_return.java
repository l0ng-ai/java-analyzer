//- /Unchecked.java
interface I<T> { T get(); }
class F<T> {
    I<T> filter(I<T> arg) { return arg; }
    <U> I<U> generic(I<U> arg) { return arg; }
    I<T> pair(I<T> arg, T value) { return arg; }
    I<T> any(Object arg) { return null; }
    I<T> wildcard(I<?> arg) { return null; }
    I<T> extendsObject(I<? extends Object> arg) { return null; }
    I<T> bounded(I<? extends Number> arg) { return null; }
    I<T> rawFormal(I arg) { return null; }
    I<T> array(I<T>[] args) { return null; }
    I<T> varargs(I<T>... args) { return null; }
    I<T>[] arrayResult(I<T> arg) { return null; }
    static I<String> stat(I<String> arg) { return null; }
}
abstract class RawSub implements I {}
abstract class ParamSub implements I<String> {}
class Unchecked {
    static I raw() { return null; }
    static I<String> strings() { return null; }
    static I<Integer> ints() { return null; }
    I<Integer> rawCall(F<String> f) { return f.filter(raw()); }
    I<Integer> rawArgument(F<String> f, I r) { return f.filter(r); }
    I<Integer> rawCast(F<String> f) { return f.filter((I)null); }
    I<Integer> rawSubtype(F<String> f, RawSub r) { return f.filter(r); }
    I<Integer> mixed(F<String> f) { return f.pair(raw(), "x"); }
    I<Integer> bounded(F<String> f) { return f.bounded(raw()); }
    I<Integer> arrays(F<String> f, I[] r) { return f.array(r); }
    I<Integer> varargs(F<String> f) { return f.varargs(raw()); }
    I<Integer> fixedVarargs(F<String> f, I[] r) { return f.varargs(r); }
    I<Integer>[] arrayResult(F<String> f) { return f.arrayResult(raw()); }
    String[] wrongArrayResult(F<String> f) { return /*@wrongArrayResult*/f.arrayResult(raw()); }
    I<Integer> staticRaw() { return F.stat(raw()); }
    I<Integer> staticTyped() { return /*@staticTyped*/F.stat(strings()); }
    I<Integer> wrongOtherArgument(F<String> f) { return f./*@wrongOtherArgument*/pair(raw(), 1); }
    I<Integer> genericRaw(F<String> f) { return f.generic(raw()); }
    I<Integer> genericTyped(F<String> f) { return f.generic(ints()); }
    I<Integer> typed(F<String> f) { return /*@typed*/f.filter(strings()); }
    I<Integer> subtype(F<String> f, ParamSub r) { return /*@subtype*/f.filter(r); }
    I<Integer> wrongArg(F<String> f) { return f./*@wrongArg*/filter(ints()); }
    I<Integer> genericWrong(F<String> f) { return /*@genericWrong*/f.generic(strings()); }
    I<Integer> objectFormal(F<String> f) { return /*@objectFormal*/f.any(raw()); }
    I<Integer> wildcardFormal(F<String> f) { return /*@wildcardFormal*/f.wildcard(raw()); }
    I<Integer> extendsObjectFormal(F<String> f) { return /*@extendsObjectFormal*/f.extendsObject(raw()); }
    I<Integer> rawFormal(F<String> f) { return /*@rawFormal*/f.rawFormal(raw()); }
    String unrelated(F<String> f) { return /*@unrelated*/f.filter(raw()); }
    I<Integer> nullArgument(F<String> f) { return /*@nullArgument*/f.filter(null); }
    I<Integer> typedCast(F<String> f) { return /*@typedCast*/f.filter((I<String>)null); }
    void inference(F<String> f) {
        var /*@erased*/value = f.filter(raw());
        var /*@parameterized*/another = f.filter(strings());
        var /*@wildcardRet*/wildcard = f.wildcard(raw());
    }
}
// A bare formal P can become parameterized only through receiver substitution.
class Wrap<P> {
    I<String> convert(P arg) { return null; }
    I<String> convertArray(P[] arg) { return null; }
    I<String> convertVarargs(P... arg) { return null; }
    I<String> zero() { return null; }
    I<String> primitive(int n) { return null; }
}
class GateControls {
    static I raw() { return null; }
    I<Integer> typed(Wrap<I<String>> w) { return w.convert(raw()); }
    I<Integer> array(Wrap<I<String>> w, I[] r) { return w.convertArray(r); }
    I<Integer> varargs(Wrap<I<String>> w) { return w.convertVarargs(raw()); }
    I<Integer> fixedVarargs(Wrap<I<String>> w, I[] r) { return w.convertVarargs(r); }
    I<Integer> object(Wrap<Object> w) { return /*@gateObject*/w.convert(raw()); }
    I<Integer> rawFormal(Wrap<I> w) { return /*@gateRawFormal*/w.convert(raw()); }
    I<Integer> wildcard(Wrap<I<?>> w) { return /*@gateWildcard*/w.convert(raw()); }
    I<Integer> zero(Wrap<I<String>> w) { return /*@gateZero*/w.zero(); }
    I<Integer> primitive(Wrap<I<String>> w) { return /*@gatePrimitive*/w.primitive(1); }
}
//? diag type-mismatch gateObject
//? diag type-mismatch gateRawFormal
//? diag type-mismatch gateWildcard
//? diag type-mismatch gateZero
//? diag type-mismatch gatePrimitive
//? diag type-mismatch wrongArrayResult
//? diag type-mismatch staticTyped
//? diag argument-mismatch wrongOtherArgument
//? diag type-mismatch typed
//? diag type-mismatch subtype
//? diag argument-mismatch wrongArg
//? diag type-mismatch genericWrong
//? diag type-mismatch objectFormal
//? diag type-mismatch wildcardFormal
//? diag type-mismatch extendsObjectFormal
//? diag type-mismatch rawFormal
//? diag type-mismatch unrelated
//? diag type-mismatch nullArgument
//? diag type-mismatch typedCast
//? diag only type-mismatch
//? diag only argument-mismatch
//? hover erased ~ "I value"
//? hover parameterized ~ "I<String> another"
//? hover wildcardRet ~ "I<String> wildcard"
