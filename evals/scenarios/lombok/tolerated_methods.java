//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor { String staticName() default ""; }
//- /lombok/Builder.java
package lombok;
public @interface Builder { boolean toBuilder() default false; }
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { boolean fluent() default false; }
//- /lombok/experimental/Tolerate.java
package lombok.experimental;
public @interface Tolerate {}
//- /other/Tolerate.java
package other;
public @interface Tolerate {}
//- /app/Bean.java
package app;

import lombok.Data;
import lombok.experimental.Tolerate;

@Data
public class Bean {
    private String /*@field*/name;
    private boolean isActive;
    private long size;

    @Tolerate
    public void /*@tolerated*/setName(Integer name) { setName(name.toString()); }

    @Tolerate
    public void setIsActive(String active) {}

    public <T extends Runnable> @Tolerate void setName(T name) {}

    /** Without the annotation this one stands for the setter. */
    public void setSize(String size) {}

    @Tolerate
    public boolean equals(Bean other) { return equals((Object) other); }
}
//- /app/Final.java
package app;

import lombok.Data;

@Data
public final class Final {
    @lombok.experimental.Tolerate
    public boolean equals(Final other) { return false; }

    int hash() { return hashCode(); }
}
//- /app/Point.java
package app;

import lombok.AllArgsConstructor;
import lombok.With;
import lombok.experimental.*;

@With
@AllArgsConstructor
public class Point {
    private int x;

    @Tolerate
    public Point withX(String x) { return withX(Integer.parseInt(x)); }
}
//- /app/Fluent.java
package app;

import lombok.Data;
import lombok.experimental.Accessors;
import lombok.experimental.Tolerate;

@Data
@Accessors(fluent = true)
public class Fluent {
    private String url;

    @Tolerate
    public Fluent url(StringBuilder url) { return url(url.toString()); }
}
//- /app/Order.java
package app;

import java.util.List;
import lombok.Builder;
import lombok.experimental.Tolerate;

@Builder(toBuilder = true)
public class Order {
    private String id;
    private List<String> lines;

    @Tolerate
    public static OrderBuilder builder(String id) { return builder().id(id); }

    public static class OrderBuilder {
        @Tolerate
        public OrderBuilder id(long id) { return id(String.valueOf(id)); }

        @Tolerate
        public OrderBuilder lines(String line) { return lines(List.of(line)); }
    }
}
//- /app/Imitation.java
package app;

import lombok.Data;
import other.Tolerate;

/** Lombok does not know this annotation. */
@Data
public class Imitation {
    private String name;

    @Tolerate
    public void setName(Integer name) {}
}
//- /app/Pair.java
package app;

import lombok.AllArgsConstructor;

/** Lombok generates the static factory whatever methods with its name there are. */
@AllArgsConstructor(staticName = "of")
public class Pair {
    private String left;
    private String right;

    public static Pair of(int left, int right) { return of("" + left, "" + right); }
}
//- /app/Box.java
package app;

import lombok.AllArgsConstructor;

@AllArgsConstructor(staticName = "of")
public class Box<T> {
    private T value;

    /** Differs from the generated factory only in the bound of the type parameter. */
    public static <T extends Number> Box<T> of(T number) { return null; }
}
//- /app/Main.java
package app;

class Main {
    void accepted(Bean bean, Point point, Fluent fluent) {
        bean./*@generated*/setName("a");
        bean./*@handwritten*/setName(1);
        bean.setName(() -> {});
        bean.setActive(true);
        bean.setIsActive("yes");
        bean.setSize("1");
        boolean same = bean.equals(bean) || bean.equals("a");
        point.withX(1).withX("2").withX(3);
        fluent.url("a").url(new StringBuilder());
        Order order = Order.builder().id("a").id(1L).lines("b").build();
        Pair pair = Pair.of(1, 2) == null ? null : Pair.of("a", "b");
        Box<String> text = Box.of("a");
        Box<Integer> number = Box.of(1);
        Order copy = order.toBuilder().id("c").build();
    }

    void rejected(Bean bean, Point point, Imitation imitation) {
        bean./*@name*/setName(1L);
        bean./*@size*/setSize(1L);
        point./*@wither*/withX(1.5);
        imitation./*@imitation*/setName("a");
    }
}
//? diag argument-mismatch name
//? diag argument-mismatch size
//? diag argument-mismatch wither
//? diag argument-mismatch imitation
//? diag exact
//? def generated -> field
//? def handwritten -> tolerated
//? rename field title ; has "setTitle(\"a\")" ; has "setName(1)" ; has "setTitle(name.toString())"
