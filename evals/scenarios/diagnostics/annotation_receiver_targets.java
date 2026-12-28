import java.lang.annotation.*;
@interface Plain {}
@Target(ElementType.PARAMETER) @interface Param {}
@Target(ElementType.TYPE_USE) @interface TU {}
@Target({ElementType.PARAMETER,ElementType.TYPE_USE}) @interface Both {}
class Receivers {
    void a(@/*@plain*/Plain Receivers this) {}
    void b(@/*@param*/Param Receivers this) {}
    void c(@TU Receivers this) {}
    void d(@Both Receivers this) {}
    void normal(@Plain Receivers r, @Param Receivers s) {}
    class Inner {
        Inner(@/*@inner_plain*/Plain Receivers Receivers.this) {}
        Inner(@/*@inner_param*/Param Receivers Receivers.this, int x) {}
        Inner(@TU Receivers Receivers.this, String x) {}
    }
}
//? diag annotation-not-applicable plain
//? diag annotation-not-applicable param
//? diag annotation-not-applicable inner_plain
//? diag annotation-not-applicable inner_param
//? diag exact
