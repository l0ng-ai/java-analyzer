//- /app/CompiledKotlin.java libdir:kotlin
package app;
public class CompiledKotlin { public static final int CODE = 1; }
//- /app/Verb.java
package app;
public enum Verb { GET, POST }
//- /app/Map.java
package app;
public @interface Map {
    Verb[] method() default {};
    int code() default 0;
    String name() default "";
    Class<?> type() default Object.class;
    Sub sub() default @Sub;
}
//- /app/Sub.java
package app;
public @interface Sub { int value() default 0; }
//- /app/Types.java
package app;
public @interface Types { Class<?>[] value(); }
//- /app/Codes.java
package app;
public interface Codes { int INHERITED = 1; class Nested { public static final int DEEP = 2; } }
//- /app/Main.java
package app;

import static app.Verb.POST;

import gen./*@import*/Missing;

@Map(method = Verb./*@on_class*/NOPE)
class Main implements Codes {
    static final int OWN = 3;

    @Map(method = Verb./*@single*/NOPE) void a() {}
    @Map(method = {Verb.GET, Verb./*@in_array*/NOPE, /*@simple*/PUT}) void b() {}
    @Map(code = 1 + Codes./*@in_binary*/NOPE) int c;
    @Map(name = Integer./*@library*/NOPE) void d() {}
    @Map(sub = @Sub(Codes./*@nested*/NOPE)) void g(@Sub(/*@param*/NOPE) int p) {}

    @Map(method = {Verb.GET, POST}, code = OWN + INHERITED + Nested.DEEP + Codes.Nested.DEEP, name = "a" + OWN,
        type = Nested.class, sub = @Sub(Main.OWN))
    void valid(@Sub(app.Codes.INHERITED) int p) {
        final int local = 1;
        @Sub(local) int q = p;
    }

    /** 漏掉 import 或不存在的类型名照常报未解析符号，和方法体一致。 */
    @Map(type = /*@unimported_class*/Generated.class, code = /*@unimported_const*/Generated.CODE) void generated(@Map(type = app./*@unimported_qualified*/Generated.class) int p) {}

    /** 编译后的 Kotlin / 生成类目录在类路径上时不报错。 */
    @Map(type = CompiledKotlin.class, code = CompiledKotlin.CODE) void compiled(@Map(type = app.CompiledKotlin.class) int p) {}

    /** 限定的类字面量和方法体里一样检查。 */
    @Map(type = Codes./*@literal*/Nope.class, sub = @Sub(1)) void literal() {}
    @Map(type = app.Codes./*@qualified_literal*/Nope.class) void qualifiedLiteral(@Map(type = Codes.Nested./*@deep_literal*/Nope.class) int p) {}
    @Types({Codes.Nested.class, Codes./*@literal_in_array*/Nope.class}) int types;
    @Types({Codes.Nested.class, app.Codes.Nested.class, Codes.Nested[].class, Inner.class, java.util.Map.Entry.class}) int validTypes;

    /** 已经在 import 上报过。 */
    @Map(type = Missing.class, code = Missing.CODE) void imported() {}

    enum Inner { @Sub(OWN) A, @Sub(/*@on_constant*/NOPE) B }
}
//- /lombok/Builder.java
package lombok;
public @interface Builder { String builderClassName() default ""; }
//- /app/Built.java
package app;
import lombok.Builder;
/** Lombok 生成的 builder 类。 */
@Map(type = Built.BuiltBuilder.class)
@Builder class Built {
    int size;
    static class ByMethod {
        @Builder String text() { return null; }
        @Builder static int number() { return 1; }
    }
    static class Sub extends ByMethod {}
    @Types({ByMethod.StringBuilder.class, ByMethod.IntBuilder.class, Sub.StringBuilder.class}) int types;
    @Map(type = Codes./*@beside_builder*/Nope.class) int other;
}
//- /app/Scopes.java
package app;
import java.util.Map;
/** 名字要按注解所在的位置解析。 */
class Scopes<T> {
    /** 类头看不见类自己的字段。 */
    @Sub(Integer.MAX_VALUE) class Header { String Integer; }
    /** 方法自己的类型参数遮蔽类的。 */
    @Sub(T.INHERITED) <T extends Codes> void method() {}
    /** 类字面量里只有类型名。 */
    String Map;
    @app.Map(type = Map.Entry.class) void literal() {}
    /** 别的初始化块里的局部类。 */
    static { class Long {} }
    @Sub((int) Long.MAX_VALUE) int field;
    /** 初始化式里的局部常量。 */
    int inSwitch = switch (0) {
        default:
            final int LOCAL = 1;
            @Sub(LOCAL) int i = LOCAL;
            yield i;
    };
    /** 匿名类和枚举常量的类体。 */
    Object anonymous = new Object() { static final int OWN = 1; @Sub(OWN) int i; };
    enum Body { A { static final int OWN = 1; @Sub(OWN) int i; } }
}
class Twin {}
/** 组件看得见记录的成员类，看不见后面初始化块里的局部类。 */
record Component(@Sub(Twin.KEY) int i) {
    static class Twin { static final int KEY = 1; }
    static { class Twin {} }
}
//- /app/Partial.java
package app;
class Partial extends /*@unread_super*/Unread {}
//- /app/UsesPartial.java
package app;
import static app.Partial.*;
/** 名字可能来自没有读到的父类型。 */
class UsesPartial {
    @Map(code = INHERITED_CONSTANT) void a() {}
    @Map(code = Partial.INHERITED_CONSTANT) void b() {}
    @Map(type = Partial.InheritedMember.class) void c() {}
}
//- /app/Inherits.java
package app;
/** `Twin` 可能是从没有读到的父类型继承来的成员类。 */
class Inherits extends Partial {
    @Sub(Twin.INHERITED_CONSTANT) int i;
    @Map(type = Twin.InheritedMember.class) int k;
    @Sub(app.Twin./*@qualified*/NOPE) int j;
}
//- /app/Imports.java
package app;
import static app.Partial.Twin;
class Imports { @Sub(Twin.IMPORTED_CONSTANT) int i; }
//- /other/UnimportedEnum.java
package other;
import app.Map;
@interface Outer { Map report(); }
class UnimportedEnum {
    @Outer(report = @Map(method = /*@unimported_enum*/Verb.GET))
    void f() {}
}
//? diag unresolved-type unread_super
//? diag unresolved-field qualified
//? diag unresolved-field on_class
//? diag unresolved-field single
//? diag unresolved-field in_array
//? diag unresolved-name simple
//? diag unresolved-field in_binary
//? diag unresolved-field beside_builder
//? diag unresolved-field literal
//? diag unresolved-field qualified_literal
//? diag unresolved-field deep_literal
//? diag unresolved-field literal_in_array
//? diag unresolved-field library
//? diag unresolved-field nested
//? diag unresolved-name param
//? diag unresolved-name on_constant
//? diag unresolved-import import
//? diag unresolved-name unimported_class
//? diag unresolved-name unimported_const
//? diag unresolved-name unimported_qualified
//? diag unresolved-name unimported_enum
//? diag exact
