interface G<T> {}
interface A extends G<String> {}
interface B extends G<Integer> {}
interface /*@bad1*/Both extends A, B {}
abstract class Parent implements G<String> {}
abstract class /*@bad2*/Child extends Parent implements B {}
interface C<T> extends G<T> {}
interface D<T> extends C<T> {}
interface /*@bad3*/Transitive extends D<String>, B {}
interface Raw extends G {}
interface /*@bad4*/RawMix extends Raw, A {}
interface F<T> extends G<T> {}
interface H<T> extends G<T> {}
interface /*@bad5*/DifferentVariables<T, U> extends F<T>, H<U> {}
interface RawGeneric<T> extends G<T> {}
interface /*@bad6*/IndirectRaw extends RawGeneric, A {}
interface Lists extends G<java.util.List<String>> {}
interface IntLists extends G<java.util.List<Integer>> {}
interface /*@bad7*/NestedArguments extends Lists, IntLists {}
interface Same extends G<String> {}
interface Good extends A, Same {}
interface SameGeneric<U> extends C<U>, D<U> {}
interface SameRaw extends Raw, RawGeneric {}
interface W1 extends G<java.util.List<?>> {}
interface W2 extends G<java.util.List<? extends Object>> {}
interface GoodWildcards extends W1, W2 {}
interface Fixed extends G<String> {}
interface RawBridge<T> extends Fixed {}
interface /*@bad8*/RawThroughNongeneric extends RawBridge, A {}
interface GoodRawThroughNongeneric extends RawBridge, Raw {}
//? diag invalid-supertype bad1
//? diag invalid-supertype bad2
//? diag invalid-supertype bad3
//? diag invalid-supertype bad4
//? diag invalid-supertype bad5
//? diag invalid-supertype bad6
//? diag invalid-supertype bad7
//? diag invalid-supertype bad8
//? diag only invalid-supertype
