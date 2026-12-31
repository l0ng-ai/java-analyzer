//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /lombok/Builder.java
package lombok;
public @interface Builder { boolean toBuilder() default false; }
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
public @interface Accessors { boolean chain() default false; }
//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String message); }
//- /org/slf4j/LoggerFactory.java
package org.slf4j;
public class LoggerFactory { public static Logger getLogger(Class<?> type) { return null; } }
//- /app/Base.java
package app;

import lombok.Getter;

@Getter
public class Base { private int size; }
//- /app/Service.java
package app;

import lombok.RequiredArgsConstructor;
import lombok.extern.slf4j.Slf4j;

@Slf4j
@RequiredArgsConstructor
public class Service extends Base {
    private final String name;

    void right() {
        this.log.info(this.name + getSize());
        log.info(name);
    }

    void wrong() {
        /*@call*/saveAll(name);
        this./*@field*/nameZz.length();
    }

    class Inner {
        void right() { getSize(); }
        void wrong() { /*@outer_call*/findAll(); }
    }
}
//- /app/Plain.java
package app;
public class Plain { protected String target; }
//- /app/Logged.java
package app;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public class Logged extends Plain {
    void wrong() { /*@suffix*/get(); }
}
//- /app/User.java
package app;

import lombok.Builder;
import lombok.Data;

@Data(staticConstructor = "of")
@Builder(toBuilder = true)
public class User {
    private String name;
    private boolean active;

    void right() {
        setName(getName());
        setActive(isActive());
        canEqual(this);
        builder().name("a").build();
        toBuilder().build();
    }

    void wrong() { /*@typo*/getNames(); }
}
//- /app/Point.java
package app;

import lombok.RequiredArgsConstructor;

@RequiredArgsConstructor(staticName = "at")
public class Point {
    private final int x;

    static Point origin() { return at(0); }
}
//- /app/Names.java
package app;

import java.util.function.IntUnaryOperator;
import lombok.RequiredArgsConstructor;
import lombok.experimental.Delegate;
import lombok.experimental.WithBy;

@RequiredArgsConstructor
public class Names {
    @Delegate private final Runnable task;
    @WithBy private final int count;

    void right(IntUnaryOperator next) { run(); withCountBy(next); }
}
//- /app/Audited.java
package app;

import lombok.Getter;
import lombok.Setter;
import lombok.experimental.Accessors;
import lombok.extern.slf4j.Slf4j;

@interface Log {}

@Slf4j
@Getter
@Setter
@Accessors(chain = true)
public class Audited {
    private int size;

    @Log void right() { setSize(1).setSize(2); }
    void wrong() {
        /*@chained*/resize(1);
        this./*@logged_field*/sizeZz = 1;
    }

    static class Builder { void wrong() { /*@nested*/build(); } }
}
//? diag unresolved-method call
//? diag unresolved-field field
//? diag unresolved-method outer_call
//? diag unresolved-method suffix
//? diag unresolved-method typo
//? diag unresolved-method chained
//? diag unresolved-field logged_field
//? diag unresolved-method nested
//? diag exact
