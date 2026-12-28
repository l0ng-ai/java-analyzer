//- /Varargs.java
import java.util.List;
import java.util.Map;
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;
@Target(ElementType.TYPE_USE) @interface A {}
class Varargs<T> {
    void parameterized(List<String>... /*@param*/param) {}
    void nestedArray(List<String>[]... /*@nested*/nested) {}
    void typeVariable(T... /*@typeVar*/typeVar) {}
    <U extends Number> void generic(U... /*@boundedTypeVar*/boundedTypeVar) {}
    <U> void array(U[]... /*@arrayVar*/arrayVar) {}
    void wildBound(List<? extends Number>... /*@upper*/upper) {}
    void wildLower(List<? super String>... /*@lower*/lower) {}
    void wildObject(List<? extends Object>... noObject) {}
    void wildUnbounded(List<?>... noUnbounded) {}
    void primitive(int... noPrimitive) {}
    void raw(List... noRaw) {}
    void strings(String... noStrings) {}
    void wildcardMap(Map<?, ?>... noMap) {}
    <U> Varargs(U... /*@ctorVar*/ctorVar) {}
    @java.lang.SafeVarargs static <U> void safe(U... noSafe) {}
    @SafeVarargs private void safePrivate(List<String>... noPrivate) {}
    @SafeVarargs final void safeFinal(List<String>... noFinal) {}
    static <U> @java.lang.SafeVarargs void safeLate(U... noLateSafe) {}
    static <U> @SuppressWarnings("unchecked") void suppressLate(U... noLateSuppress) {}
    @SuppressWarnings("un" + "checked") void suppressFolded(List<String>... noFolded) {}
    static final String KEY = "unchecked";
    @SuppressWarnings(KEY) void suppressConst(List<String>... noConstant) {}
    @SuppressWarnings({"rawtypes", "unused"}) void suppressOther(List<String>... /*@otherSuppress*/otherSuppress) {}
    @SafeVarargs <U> Varargs(String tag, U... noCtor) {}
    @SuppressWarnings("unchecked") void suppress(List<String>... noSuppress) {}
    void suppressedParameter(@SuppressWarnings("unchecked") List<String>... /*@paramSuppressed*/paramSuppressed) {}
    @SuppressWarnings("varargs") void suppressVarargs(List<String>... /*@wrongSuppress*/wrongSuppress) {}
    static class B<X extends Number> {}
    void bounded(B<? extends Number>... /*@boundedWild*/boundedWild) {}
    void boundedWildcard(B<?>... noBoundedWildcard) {}
    class Inner<U> {}
    void innerParam(Inner<String>... /*@inner*/inner) {}
    class PlainInner {}
    void outerParam(Varargs<String>.PlainInner... /*@outer*/outer) {}
    void outerImplicit(PlainInner... /*@implicit*/implicit) {}
    void outerWildcard(Varargs<?>.PlainInner... noOuterWildcard) {}
    void bothWildcard(Varargs<?>.Inner<?>... noBothWildcard) {}
    void annotated(List<@A String> @A []... /*@annotated*/annotated) {}
    void regularArray(List<String>[] noArray) {}
    record SafeExplicit<U>(U... noSafeExplicit) {
        @SafeVarargs public SafeExplicit(U... noSafeExplicit) { this.noSafeExplicit = noSafeExplicit; }
    }
    record Explicit<U>(U... explicitCtor) {
        public Explicit(U... /*@explicitCtor*/explicitCtor) { this.explicitCtor = explicitCtor; }
    }
}
interface Interface {
    <U> void abstractMethod(U... /*@abstractVar*/abstractVar);
}
class Shadow {
   @interface SafeVarargs {}
   @SafeVarargs
   static <U> void shadow(U... /*@shadowed*/shadowed) {}
}
@SuppressWarnings("unchecked")
class ClassSuppressed {
    <U> void f(U... noClassSuppressed) {}
}
//? diag unchecked param
//? diag unchecked nested
//? diag unchecked typeVar
//? diag unchecked boundedTypeVar
//? diag unchecked arrayVar
//? diag unchecked upper
//? diag unchecked lower
//? diag unchecked ctorVar
//? diag unchecked otherSuppress
//? diag unchecked paramSuppressed
//? diag unchecked wrongSuppress
//? diag unchecked boundedWild
//? diag unchecked inner
//? diag unchecked outer
//? diag unchecked implicit
//? diag unchecked annotated
//? diag unchecked explicitCtor
//? diag unchecked abstractVar
//? diag unchecked shadowed
//? diag only unchecked
//? diag none
