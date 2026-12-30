//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/NonNull.java
package lombok;
public @interface NonNull {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {}
//- /org/jetbrains/annotations/NotNull.java
package org.jetbrains.annotations;
public @interface NotNull {}
//- /app/User.java
package app;

import java.util.List;
import lombok.AllArgsConstructor;
import lombok.Data;

@Data
@AllArgsConstructor
public class User {
    private String name;
    private long age;
    private List<? extends Number> scores;
    private String[] tags;

    User(String name) {
        this(name, 1, null, null);
    }

    User(long age) {
        /*@this_call*/this(age, "a", null, null);
    }
}
//- /app/Box.java
package app;

import lombok.NonNull;
import lombok.RequiredArgsConstructor;

@RequiredArgsConstructor
public class Box<T> {
    private final T value;
    @NonNull private Runnable task;
    private int unused;
    private final int done = 1;
}
//- /app/TextBox.java
package app;

public class TextBox extends Box<String> {
    TextBox() {
        super("a", () -> {});
    }

    TextBox(int size) {
        /*@super_call*/super(size, () -> {});
    }

    TextBox(String text) {
        /*@super_count*/super(text);
    }
}
//- /app/Level.java
package app;

import lombok.Getter;
import lombok.RequiredArgsConstructor;

@Getter
@RequiredArgsConstructor
public enum Level {
    LOW(1, "low"),
    /*@constant*/MIDDLE("middle", 2),
    /*@constant_count*/HIGH(3),
    TOP(4, "top") {
        @Override
        public String toString() {
            return "top";
        }
    };

    private final int code;
    private final String text;
}
//- /app/Span.java
package app;

import lombok.With;

// Java declares this constructor, not Lombok
@With
public record Span(int from, int to) {}
//- /app/Order.java
package app;

import java.util.List;
import lombok.Builder;

@Builder
public class Order {
    private String id;
    private long count;
    private List<String> items;
}
//- /app/Parsed.java
package app;

import lombok.Builder;

@Builder
public class Parsed {
    private int number;

    // Lombok keeps this field, and its setter takes a String
    public static class ParsedBuilder {
        private String number;

        public Parsed build() {
            return new Parsed(Integer.parseInt(number));
        }
    }
}
//- /app/Digit.java
package app;

import java.util.function.Supplier;
import lombok.AllArgsConstructor;

@AllArgsConstructor
public class Digit {
    private Supplier<Byte> value;
}
//- /app/Marked.java
package app;

import lombok.RequiredArgsConstructor;
import org.jetbrains.annotations.NotNull;

@RequiredArgsConstructor
public class Marked {
    @NotNull String text;
    int count;
}
//- /app/Main.java
package app;

import java.util.ArrayList;
import java.util.List;

class Main {
    void wrong() {
        new /*@swapped*/User(1, "a", null, null);
        new /*@element*/User("a", 1, List.of("x"), null);
        new /*@generic*/Box<String>(1, () -> {});
        new /*@diamond*/Box<>("a", "b");
        new /*@record*/Span("a", 2);
        Level./*@value_of*/valueOf(1);
        Order.builder()./*@builder*/id(1);
        Order.builder().id("a")./*@builder_chain*/items(List.of(1));
    }

    void right(Integer boxed, char letter) {
        new User("a", 1, List.of(1, 2.0), new String[] {"a"});
        new User(null, boxed, new ArrayList<>(), null);
        new User("a", letter, null, null);
        new Box<String>("a", Main::run);
        Box<List<String>> lists = new Box<>(new ArrayList<>(), () -> {});
        new Marked("x");
        new Span(letter, 2).withTo(3);
        Level.valueOf("LOW");
        Parsed.builder().number("1").build();
        new Digit(() -> 1);
        Order.builder().id("a").count(letter).items(new ArrayList<>()).build();
    }

    static void run() {}
}
//? diag argument-mismatch this_call
//? diag argument-mismatch super_call
//? diag argument-mismatch super_count
//? diag argument-mismatch constant
//? diag argument-mismatch constant_count
//? diag argument-mismatch swapped
//? diag argument-mismatch element
//? diag argument-mismatch generic
//? diag argument-mismatch diamond
//? diag argument-mismatch record
//? diag argument-mismatch value_of
//? diag argument-mismatch builder
//? diag argument-mismatch builder_chain
//? diag exact
