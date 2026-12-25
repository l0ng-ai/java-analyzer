// 限定类型名前面的注解（JLS 9.7.4）。声明开头可以写声明注解，类型参数后面也算；
// 只有被注解的那一段是类型、并且后面各段都是非静态的成员类时，才能写类型注解。
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;
import java.util.List;

class Outer<T> {
    class Inner {
        class Deep {}
        static class DeepStatic {}
    }
    static class Nested {
        class InNested {}
    }
    interface Face {}
}

class Uses {
    @Target(ElementType.TYPE_USE)
    @interface Use {}

    @Target({ElementType.METHOD, ElementType.FIELD})
    @interface Decl {}

    @Use Outer.Inner field;
    @Use Outer<String>.Inner[] generic;
    @Use Outer.Inner.Deep deep;
    Outer.@Use Inner.Deep middle;
    Outer.Nested.@Use InNested last;
    Outer.@Use Nested.InNested nested;
    List<@Use Outer.Inner> argument;

    @/*@static_field*/Use Outer.Nested staticField;
    @/*@face*/Use Outer.Face face;
    @/*@in_nested*/Use Outer.Nested.InNested inNested;
    @/*@deep_static*/Use Outer.Inner.DeepStatic deepStatic;
    Outer.@/*@middle_static*/Use Inner.DeepStatic middleStatic;
    List<@/*@argument*/Use Outer.Nested> staticArgument;
    java.@/*@package*/Use lang.String inPackage;

    <T> @Decl java.lang.String declAfter() { return null; }
    <T> @Decl Outer.Nested[] declAfterArray() { return null; }
    <T> @Use Outer.Inner useAfter() { return null; }
    <T> @/*@use_after*/Use java.lang.String usePackageAfter() { return null; }
    <T> @/*@use_after_static*/Use Outer.Nested useStaticAfter() { return null; }
    <T> java.lang.@/*@decl_late*/Decl String declLate() { return null; }

    Object body(@Use Outer.Inner param, @Use Outer.Inner... rest) {
        @Use Outer.Inner local = param;
        for (@Use Outer.Inner each : rest) {}
        Object cast = (@/*@cast*/Use Outer.Nested) null;
        return (@Use Outer.Inner) local;
    }

    static class Variable<V extends Outer> { @/*@variable_static*/Use V.Nested viaVariable; }
    Class<?> literal = @/*@literal*/Use Outer.Nested.class;

    // javac 不检查这些位置上的静态嵌套，但包名前面仍然不行
    static class Bounds<T extends @Use Outer.Nested> {}
    static class BadBounds<T extends @/*@bound*/Use java.lang.String> {}
}
//? diag annotation-not-applicable static_field
//? diag annotation-not-applicable face
//? diag annotation-not-applicable in_nested
//? diag annotation-not-applicable deep_static
//? diag annotation-not-applicable middle_static
//? diag annotation-not-applicable argument
//? diag annotation-not-applicable package
//? diag annotation-not-applicable use_after
//? diag annotation-not-applicable use_after_static
//? diag annotation-not-applicable decl_late
//? diag annotation-not-applicable cast
//? diag annotation-not-applicable bound
//? diag annotation-not-applicable variable_static
//? diag annotation-not-applicable literal
//? diag exact
