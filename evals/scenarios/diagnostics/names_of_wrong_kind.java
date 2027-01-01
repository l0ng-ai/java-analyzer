//- /app/Limits.java
package app;

public class Limits {
    public static final int MAX = 10;
}
//- /app/Main.java
package app;

import static app.Limits.MAX;

import java.util.List;

@interface Name {
    String value();
}

class Main {
    private Object config;

    Object field = /*@field*/Limits;
    /*@type*/MAX size;

    @Name(/*@annotation*/String)
    void run(Object value) {
        Object local = /*@local*/String;
        run(java.util./*@qualified*/List);
        run(java./*@package*/util);
        if (value == /*@compare*/List) {
            run(/*@literal*/config.class);
        }
    }
}
//? diag unresolved-name field
//? diag unresolved-type type
//? diag unresolved-name annotation
//? diag unresolved-name local
//? diag unresolved-name qualified
//? diag unresolved-name package
//? diag unresolved-name compare
//? diag unresolved-type literal
