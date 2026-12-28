import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface TypeUse {}
class T<E> {
    class Inner<F> {
        Inner(@TypeUse T<E> T.this, final int n, String... values) {}
        void f(T<E>.@TypeUse Inner<F> this, final int n) {}
    }
    void f(@TypeUse T<E> this, final int n, @TypeUse String... values) {}
    void qualified(T<E> T.this) {}
    void ordinary(final int n, String... values) {}
}
//? diag none
