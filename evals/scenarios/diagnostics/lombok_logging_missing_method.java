//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}

//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String message); }

//- /app/DemoService.java
package app;
import lombok.extern.slf4j.Slf4j;

@Slf4j
public class DemoService {
    public void renamed() { log.info("renamed"); }

    public void caller() {
        renamed();
        /*@implicit*/missing();
        this./*@qualified*/missing();
    }

    class Inner {
        void call() { renamed(); /*@outer*/missingOuter(); }
    }
}

//- /app/Child.java
package app;
class Child extends DemoService {
    void call() { /*@inherited*/missingInherited(); }
}
//? diag unresolved-method implicit
//? diag unresolved-method qualified
//? diag unresolved-method outer
//? diag unresolved-method inherited
//? diag exact
