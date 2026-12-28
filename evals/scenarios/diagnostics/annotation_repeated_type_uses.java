import java.lang.annotation.*;
import java.util.List;
@Target(ElementType.TYPE_USE) @interface A {}
@Target(ElementType.TYPE_USE) @Repeatable(Bs.class) @interface B {}
@Target(ElementType.TYPE_USE) @interface Bs { B[] value(); }
@Target(ElementType.TYPE_USE) @java.lang.annotation . Repeatable(SpacedList.class) @interface Spaced {}
@Target(ElementType.TYPE_USE) @interface SpacedList { Spaced[] value(); }
@interface NotRepeatable {}
@NotRepeatable @Target(ElementType.TYPE_USE) @interface C {}
class Main {
    List<@A /*@argument*/@A String> bad1;
    String @A /*@array*/@A [] bad2;
    String @A [] @A [] good1;
    List<@B @B String> good2;
    List<@Spaced @Spaced String> spaced;
    List<@C /*@custom*/@C String> customMeta;
    Object bad3() { return new String @A /*@new_array*/@A [1]; }
    Object good3() { return new String @A [1] @A [2]; }
    String bad4 @A /*@trailing*/@A [];
    String good4 @A [] @A [];
    void bad5(String @A /*@varargs*/@A ... s) {}
    void good5(String @A [] @A ... s) {}
    List<@A String> one;
    java.util.Map<@A String, @A Integer> separate;
    <T extends @A /*@bound*/@A Number> void bad6() {}
    List<@A /*@wildcard*/@A ?> bad7;
    Object bad8(Object o) { return (@A /*@cast*/@A String)o; }
    class Outer { class Inner {} }
    @A Outer.@A Inner nested;
}
//? diag invalid-annotation custom
//? diag invalid-annotation argument
//? diag invalid-annotation array
//? diag invalid-annotation new_array
//? diag invalid-annotation trailing
//? diag invalid-annotation varargs
//? diag invalid-annotation bound
//? diag invalid-annotation wildcard
//? diag invalid-annotation cast
//? diag exact
