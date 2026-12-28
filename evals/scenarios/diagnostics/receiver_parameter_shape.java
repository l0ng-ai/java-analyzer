import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface TypeUse {}
record R(R /*@recordReceiver*/this) {}
class T {
    java.util.function.Consumer<T> c = (T /*@lambdaReceiver*/this) -> {};
    void late(int n, T /*@late*/this) {}
    void duplicate(T this, T /*@duplicate*/this) {}
    void modifiers(/*@final*/final T this) {}
    void varargs(T /*@varargs*/... this) {}
    void array(T this/*@array*/[]) {}
    class InnerLate { InnerLate(int n, T T./*@ctorLate*/this) {} }
    class InnerDuplicate { InnerDuplicate(T T.this, T T./*@ctorDuplicate*/this) {} }
    class InnerFinal { InnerFinal(/*@ctorFinal*/final T T.this) {} }
    class InnerArray { InnerArray(T T.this/*@ctorArray*/[]) {} }
    void badAnnotation(T /*@annotation*/@TypeUse this) {}
    void annotatedVarargs(T @TypeUse /*@annotatedVarargs*/... this) {}
}
//? diag invalid-declaration late
//? diag invalid-declaration duplicate
//? diag illegal-modifiers final
//? diag invalid-declaration varargs
//? diag invalid-declaration array
//? diag invalid-declaration ctorLate
//? diag invalid-declaration ctorDuplicate
//? diag illegal-modifiers ctorFinal
//? diag invalid-declaration ctorArray
//? diag invalid-declaration annotation
//? diag invalid-declaration annotatedVarargs
//? diag invalid-declaration recordReceiver
//? diag invalid-declaration lambdaReceiver
//? diag exact
