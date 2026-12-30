//- /Cases.java
import java.util.List;
import java.lang.annotation.*;
class Cases {
    @Retention(RetentionPolicy.RUNTIME) @Target({ElementType.METHOD, ElementType.CONSTRUCTOR})
    @interface SafeVarargs {}
    static void plain(List<String>... /*@plainDecl*/args) {}
    static void wildcard(List<?>... args) {}
    static void objectWildcard(List<? extends Object>... args) {}
    static void bounded(List<? extends Number>... /*@boundDecl*/args) {}
    @java.lang.SafeVarargs static void safe(List<String>... args) {}
    @SafeVarargs static void fake(List<String>... /*@fakeDecl*/args) {}
    @SuppressWarnings("unchecked") static void suppressedDeclaration(List<String>... args) {}
    static <T> void inferred(T... /*@inferredDecl*/args) {}
    static class Holder<T> { final void accept(T... /*@holderDecl*/args) {} }
    static class Construct { Construct(List<String>... /*@ctorDecl*/args) {} }
    static class SafeConstruct { @java.lang.SafeVarargs SafeConstruct(List<String>... args) {} }
    static class GenericConstruct<T> { GenericConstruct(T... /*@genericCtorDecl*/args) {} }
    void use(List<String> one, List<String>[] array,
             Holder<List<String>> typed, Holder<String> plainHolder) {
        /*@empty*/plain();
        /*@single*/plain(one);
        /*@many*/plain(one,one);
        plain(array);
        plain((List<String>[])null);
        wildcard(one);
        objectWildcard(one);
        /*@bounded*/bounded();
        safe(one);
        /*@fake*/fake(one);
        /*@suppressedTarget*/suppressedDeclaration(one);
        typed./*@typed*/accept(one);
        plainHolder.accept("x");
        new /*@ctor*/Construct(one);
        new SafeConstruct(one);
        new /*@genericCtor*/GenericConstruct<List<String>>(one);
        new GenericConstruct<String>("x");
        inferred("x");
    }
    @SuppressWarnings("unchecked") void suppressedCaller(List<String> one) { plain(one); }
}
//? diag unchecked plainDecl
//? diag unchecked boundDecl
//? diag unchecked fakeDecl
//? diag unchecked inferredDecl
//? diag unchecked holderDecl
//? diag unchecked ctorDecl
//? diag unchecked genericCtorDecl
//? diag unchecked empty
//? diag unchecked single
//? diag unchecked many
//? diag unchecked bounded
//? diag unchecked fake
//? diag unchecked suppressedTarget
//? diag unchecked typed
//? diag unchecked ctor
//? diag unchecked genericCtor
//? diag only unchecked
