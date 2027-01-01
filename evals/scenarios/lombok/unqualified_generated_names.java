//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {
    boolean toBuilder() default false;
    @interface Default {}
}
//- /lombok/Value.java
package lombok;
public @interface Value {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor { String staticName() default ""; }
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /lombok/experimental/WithBy.java
package lombok.experimental;
public @interface WithBy {}
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { String[] prefix() default {}; }
//- /lombok/experimental/Helper.java
package lombok.experimental;
public @interface Helper {}
//- /factory/Range.java
package factory;

@lombok.Data(staticConstructor = "of")
public class Range {
    Range() {}

    Range copy() { return of(); }
}
//- /members/Task.java
package members;

import java.util.function.IntUnaryOperator;

class Task {
    @lombok.experimental.WithBy final int count;

    Task(int count) { this.count = count; }

    @lombok.experimental.Delegate Runnable task() { return null; }

    @lombok.Builder Task copy() { return this; }

    @lombok.Getter
    class Step {
        Task next(IntUnaryOperator change) { return withCountBy(change); }
    }
}

@lombok.Getter
class Job extends Task {
    Job() { super(1); }

    void start() {
        run();
        builder();
    }
}
//- /members/Entry.java
package members;

import lombok.Getter;
import lombok.experimental.Accessors;

record Entry(@Getter @Accessors(prefix = "stored") int storedId) {
    int id() { return getId(); }
}

@Getter
class Holder {
    Object value = new Object() {
        @Getter @Accessors(prefix = "stored") int storedId;

        int id() { return getId(); }
    };
}
//- /members/Bodies.java
package members;

import static factory.Range.*;

import java.util.ArrayList;
import lombok.Getter;
import lombok.experimental.Accessors;
import lombok.experimental.Helper;

@Getter
class Bodies {
    static final String PREFIX = "stored";

    Object list = new ArrayList<>() {
        @Getter @Accessors(prefix = PREFIX) int storedCount;

        private int count() { return getCount(); }
    };

    factory.Range range() { return of(); }

    int help() {
        @Helper
        class Adder { int plus(int other) { return other + 1; } }
        return plus(1);
    }
}

@Getter
@Accessors(prefix = Bodies.PREFIX)
class Constant {
    int storedId;

    class Inner { int id() { return getId(); } }
}

enum Level {
    LOW {
        @Getter @Accessors(prefix = "stored") int storedId;

        int id() { return getId(); }
    };

    abstract int id();
}

@lombok.Builder
class Made {
    String name;

    static class MadeBuilder {
        MadeBuilder twice() { return name(name + name); }
    }
}
//- /app/Defaults.java
package app;

import lombok.*;

/** `@Builder.Default` 的初值会被移走：`final` 字段照样有 `withX`，也是必需的构造参数。 */
@Value
@Builder(toBuilder = true)
@With
@RequiredArgsConstructor(staticName = "of")
class Defaults {
    @Builder.Default int retries = 3;
    @Builder.Default String status = "new";

    Defaults next() { return withRetries(retries + 1).withStatus("next"); }

    static Defaults first() { return of(1, "first"); }
}
//- /app/ImportedDefault.java
package app;

import lombok.*;
import lombok.Builder.Default;

@Builder
@AllArgsConstructor
class ImportedDefault {
    @With @Default private final int retries = 3;

    ImportedDefault next() { return withRetries(retries + 1); }
}
//? diag none
