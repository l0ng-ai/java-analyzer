import java.util.List;
import java.util.function.Function;
import java.lang.annotation.*;
@interface Plain {}
@Retention(RetentionPolicy.RUNTIME) @interface RuntimePlain {}
@Target(ElementType.TYPE_USE) @interface TypeUse {}
@java.lang.annotation . Target(ElementType.TYPE_USE) @interface SpacedTarget {}
@Plain class Main<@Plain T> {
    @Plain String legitimate;
    List<@/*@argument*/Plain String> one;
    List<@/*@runtime*/RuntimePlain String> two;
    String @/*@dimension*/Plain [] three;
    List<@SpacedTarget String> four;
    List<@TypeUse String> five;
    <X extends @/*@bound*/Plain Number> void bound() {}
    void thrown() throws @/*@throws*/Plain Exception {}
    boolean inst(Object o) { return o instanceof @/*@instanceof*/Plain String; }
    Object cast(Object o) { return (@/*@cast*/Plain String)o; }
    Object create() { return new @/*@new*/Plain Object(); }
    Object arr() { return new String @/*@new_array*/Plain [1]; }
    Function<String,Integer> ref = @/*@ref*/Plain String::length;
    record Rec(@Plain String x) {}
    void valid(@Plain String s) { @Plain String t = s; System.out.println(t); }
}
//? diag annotation-not-applicable argument
//? diag annotation-not-applicable runtime
//? diag annotation-not-applicable dimension
//? diag annotation-not-applicable bound
//? diag annotation-not-applicable throws
//? diag annotation-not-applicable instanceof
//? diag annotation-not-applicable cast
//? diag annotation-not-applicable new
//? diag annotation-not-applicable new_array
//? diag annotation-not-applicable ref
//? diag only annotation-not-applicable
//? diag exact
