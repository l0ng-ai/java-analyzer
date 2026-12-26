//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Getter.java
package lombok;
public @interface Getter { boolean lazy() default false; }
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder {}
//- /app/Theme.java
package app;

import lombok.Data;

@Data
public class Theme {
    private String name;

    public static class Status {}

}
//- /app/Built.java
package app;

import lombok.experimental.SuperBuilder;

@SuperBuilder
public class Built {
    private int size;

    static Built.BuiltBuilderImpl impl() { return null; }
}
//- /app/Parcel.java
package app;

import lombok.Builder;

@Builder
public class Parcel {
    private int weight;
}
//- /app/Lazy.java
package app;

import lombok.Getter;

public class Lazy {
    private final String host;

    /** 初值移进 getter，构造之后才执行。 */
    @Getter(lazy = true)
    private final int length = host.length();

    Lazy(String host) {
        this.host = host;
    }
}
//- /app/Id.java
package app;

import lombok.Getter;

public class Id {
    @Getter private final int /*@field*/value;
}
//- /app/Port.java
package app;

import lombok.Getter;

public class Port {
    @Getter private final int number;

    Port(int number) {
        if (number > 0) this.number = number;
    /*@constructor*/}
}
//- /lombok/experimental/FieldDefaults.java
package lombok.experimental;
public @interface FieldDefaults {}
//- /app/Message.java
package app;

import lombok.Data;
import lombok.experimental.FieldDefaults;

@Data
@FieldDefaults
public class Message {
    private String text;

    static Object send(Message message) { return message./*@method*/sendNow(); }
}
//- /app/Main.java
package app;

/** Lombok 不会加的东西照样检查：不存在的成员类型、没有覆写任何方法的 `@Override`。 */
class Main extends Theme {
    Theme.Status status;
    Theme./*@type*/Missing missing;
    Parcel.ParcelBuilder builder;
    Parcel./*@builder*/ParcelMaker maker;

    @/*@override*/Override public void rename() {}
}
//? diag exact
//? diag unresolved-type type
//? diag unresolved-type builder
//? diag invalid-override override
//? diag unresolved-method method
//? diag uninitialized-final-field field
//? diag uninitialized-final-field constructor
