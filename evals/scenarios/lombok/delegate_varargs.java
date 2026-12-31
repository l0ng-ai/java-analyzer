//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {
    Class<?>[] types() default {};
    Class<?>[] excludes() default {};
}
//- /org/log/Logger.java lib:log
package org.log;
public interface Logger {
    void info(String message);
    void info(String format, Object... args);
}
//- /app/Source.java
package app;
import java.util.List;
class Source<T> {
    public int sum(int... values) { return 0; }
    public void items(T... items) { }
    public <E> List<E> listOf(E... items) { return null; }
    public void rows(String[]... rows) { }
    public void array(Object[] items) { }
    @Deprecated public void old() { }
}
//- /app/Service.java
package app;
import java.util.List;
import lombok.experimental.Delegate;
import org.log.Logger;
class Service {
    @Delegate Logger log;
    @Delegate Source<String> source;
}
class Raw { @Delegate Source source; }
class Typed {
    static class Impl implements Logger {
        public void info(String message) { }
        public void info(String format, Object... args) { }
    }
    @Delegate(types = Logger.class) Impl log;
}
class Audited {
    @Delegate Logger log;
    public void info(int code) { }
    void inside() { info("{} {} {}", 1, "two", 3L); }
}
class Written {
    @Delegate Logger log;
    public void info(String format, Object[] args) { }
}
class Excluded {
    interface Skipped { void info(String format, Object[] args); }
    @Delegate(excludes = Skipped.class) Logger log;
}
//- /app/Order.java
package app;
import lombok.experimental.Delegate;
interface Api {
    @Deprecated void stop();
    void send(Object... items);
}
class Root {
    public void stop() { }
    public void send(Object[] items) { }
}
class Middle extends Root { }
class Impl extends Middle implements Api { }
class Order {
    @Delegate Impl impl;
    public void send(int code) { }
}
//- /app/Checked.java
package app;
import lombok.experimental.Delegate;
class Checks<T> {
    @Deprecated public boolean equals(Object other) { return true; }
    @Deprecated public String toString() { return ""; }
    public boolean equals(Checks<T> other) { return true; }
}
class Checked { @Delegate Checks<String> checks; }
//- /app/Use.java
package app;
import java.util.List;
class Use {
    void clean(Service service, Raw raw, Typed typed, Audited audited, Written written, Excluded excluded) {
        service.info("started");
        service.info("{}", 1);
        service.info("{} {}", "a", 2);
        service.info("{} {}", new Object[] {"a", 2});
        int none = service.sum();
        int three = service.sum(1, 2, 3);
        service.items();
        service.items("a", "b");
        List<String> list = service.listOf("a", "b");
        service.rows(new String[0], new String[0]);
        service.array(new Object[0]);
        raw.items("a", 1);
        typed.info("{} {}", "a", 2);
        audited.info(404);
        audited.info("{}", 1);
        audited.info("{} {}", "a", 2);
        written.info("{}", new Object[] {1});
        excluded.info("started");
        service./*@old*/old();
    }
    void superclassFirst(Order order) {
        order.stop();
        order.send(new Object[] {1});
        order./*@order*/send(1, 2);
    }
    void objectMethods(Checked checked, Checks<String> checks) {
        checked./*@objectEquals*/equals("a");
        checked./*@objectToString*/toString();
        checked./*@ownEquals*/equals(checks);
    }
    void wrong(Written written) {
        written./*@written*/info("{}", 1);
    }
    void signature(Service service) { service.sum(/*@sum*/1); }
}
//? diag argument-mismatch written
//? diag argument-mismatch order
//? diag exact
//? diag only deprecated
//? sig sum ~ "int... values"
//? diag deprecated old
//? def objectEquals -> lib java.lang.Object#equals
//? def objectToString -> lib java.lang.Object#toString
//? hover ownEquals ~ "Checks"
