//- /lib/Named.java libdir:lib
package lib;
import java.lang.annotation.*;
@Repeatable(NamedList.class)
@Target({ElementType.TYPE, ElementType.FIELD, ElementType.METHOD})
public @interface Named { String value() default ""; }
//- /lib/NamedList.java libdir:lib
package lib;
import java.lang.annotation.*;
@Target(ElementType.TYPE)
public @interface NamedList { Named[] value(); }
//- /lib/Anywhere.java libdir:lib
package lib;
import java.lang.annotation.*;
@Repeatable(Anywhere.List.class)
public @interface Anywhere {
    @interface List { Anywhere[] value(); }
}
//- /lib/OnTypes.java libdir:lib
package lib;
import java.lang.annotation.*;
@Repeatable(OnTypes.List.class)
@Target({ElementType.TYPE_USE, ElementType.FIELD})
public @interface OnTypes {
    @Target(ElementType.TYPE_USE) @interface List { OnTypes[] value(); }
}
//- /lib/Once.java libdir:lib
package lib;
public @interface Once {}
//- /app/Main.java
package app;
import lib.*;

@Named("a") @Named("b")
class Main {
    /*@field*/@Named("a") @Named("b") int field;
    /*@method*/@Named("a") @lib.Named("b") void method() {}
    @Named("a") int single;

    @Anywhere @Anywhere int anywhere;
    @Anywhere @Anywhere void anywhere(@Anywhere @Anywhere int p) { @Anywhere @Anywhere int local = p; }
    @OnTypes @OnTypes String type;
    @Once /*@once*/@Once int once;
}

@Named("a") /*@explicit*/@NamedList({}) @Named("b")
class Explicit {}
@Named("a") @NamedList({})
class SingleBesideContainer {}
//? diag invalid-annotation field
//? diag invalid-annotation method
//? diag invalid-annotation once
//? diag invalid-annotation explicit
//? diag exact
