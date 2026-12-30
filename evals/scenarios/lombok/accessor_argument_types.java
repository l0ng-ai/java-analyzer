//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { boolean chain() default false; boolean fluent() default false; }
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /lombok/experimental/ExtensionMethod.java
package lombok.experimental;
public @interface ExtensionMethod { Class<?>[] value(); }
//- /app/Bean.java
package app;

import java.util.List;
import lombok.Data;

@Data
public class Bean {
    private String name;
    private long size;
    private Number number;
    private List<String> tags;
    private Runnable task;

    void reset(Domain domain) {
        setName("");
        /*@unqualified*/setName(domain);
    }
}
//- /app/Domain.java
package app;

public class Domain {}
//- /app/Box.java
package app;

import lombok.Setter;

@Setter
public class Box<T> {
    private T value;
}
//- /app/TextBox.java
package app;

public class TextBox extends Box<String> {
    public void setValue(Domain domain) {}
}
//- /app/Point.java
package app;

import lombok.AllArgsConstructor;
import lombok.With;

@With
@AllArgsConstructor
public class Point {
    private int x;
}
//- /app/Fluent.java
package app;

import lombok.Data;
import lombok.experimental.Accessors;

@Data
@Accessors(fluent = true, chain = true)
public class Fluent {
    private String first;
    private String second;
}
//- /app/Overloads.java
package app;

public class Overloads {
    public void setName(Domain domain) {}
}
//- /app/ByField.java
package app;

import lombok.Data;
import lombok.experimental.Delegate;

@Data
public class ByField {
    private String name;
    @Delegate private final Overloads overloads = new Overloads();
}
//- /app/ByMethod.java
package app;

import lombok.Setter;
import lombok.experimental.Delegate;

@Setter
public class ByMethod {
    private String name;

    @Delegate Overloads overloads() { return new Overloads(); }
}
//- /app/ByMethodBelow.java
package app;

import lombok.experimental.Delegate;

public class ByMethodBelow extends Bean {
    @Delegate Overloads overloads() { return new Overloads(); }

    void reset(Domain domain) {
        setName(domain);
        new Object() { void run() { setName(domain); } }.run();
    }
}
//- /app/AnyValue.java
package app;

public class AnyValue {
    public void setValue(Object... values) {}
}
//- /app/ByVarargs.java
package app;

import lombok.experimental.Delegate;

public class ByVarargs extends Box<String> {
    @Delegate private final AnyValue any = new AnyValue();
}
//- /app/SameName.java
package app;

import lombok.Data;
import lombok.Setter;

/** Both setters would be named setActive. The one from the annotation on the class is generated. */
@Data
public class SameName {
    @Setter private boolean isActive;
    private String active;
}
//- /app/Extensions.java
package app;

public class Extensions {
    public static void setName(Bean bean, Domain domain) {}
}
//- /app/Extended.java
package app;

import lombok.experimental.ExtensionMethod;

@ExtensionMethod(Extensions.class)
class Extended {
    void run(Bean bean, Domain domain) {
        bean.setName(domain);
    }
}
//- /app/Handwritten.java
package app;

import lombok.Data;

/** The handwritten method stands for the setter of isActive, so setActive belongs to the other field. */
@Data
public class Handwritten {
    private boolean isActive;
    private String active;

    void setIsActive(int value) {}
}
//- /app/Main.java
package app;

import java.util.ArrayList;
import java.util.List;

class Main {
    void rejected(Bean bean, Box<String> box, TextBox textBox, Point point, Fluent fluent, SameName same, Domain domain) {
        bean./*@name*/setName(domain);
        bean./*@size*/setSize("1");
        bean./*@number*/setNumber("1");
        bean./*@tags*/setTags(new ArrayList<Integer>());
        box./*@box*/setValue(1);
        textBox./*@textBox*/setValue(1);
        point./*@wither*/withX("1");
        fluent.first("a")./*@fluent*/second(domain).first(domain);
        same./*@same*/setActive(true);
    }

    void accepted(Bean bean, Box<Object> box, Box raw, TextBox textBox, Point point, Domain domain) {
        bean.setName(null);
        bean.setSize(1);
        bean.setSize('a');
        bean.setNumber(1);
        bean.setTags(new ArrayList<>());
        bean.setTags(List.of("a"));
        bean.setTask(() -> {});
        bean.setTask(this::toString);
        box.setValue(domain);
        raw.setValue(1);
        textBox.setValue("a");
        textBox.setValue(domain);
        point.withX('a').withX(1);
    }

    /** The delegated overload accepts the argument. */
    void delegated(ByField field, ByMethod method, ByMethodBelow below, List<? extends ByMethodBelow> all, ByVarargs varargs, Domain domain) {
        field.setName(domain);
        method.setName(domain);
        below.setName(domain);
        all.forEach(each -> each.setName(domain));
        varargs.setValue(1);
    }

    void sameName(SameName same, Handwritten handwritten) {
        same.setActive("a");
        handwritten.setActive("a");
        handwritten./*@handwritten*/setActive(true);
    }
}
//? diag argument-mismatch unqualified
//? diag argument-mismatch name
//? diag argument-mismatch size
//? diag argument-mismatch number
//? diag argument-mismatch tags
//? diag argument-mismatch box
//? diag argument-mismatch textBox
//? diag argument-mismatch wither
//? diag argument-mismatch fluent
//? diag argument-mismatch same
//? diag argument-mismatch handwritten
//? diag exact
