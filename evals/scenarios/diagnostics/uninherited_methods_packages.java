//- /a/Base.java
package a;

public class Base {
    void init() { }
    String format(String s) { return s; }
    static int size() { return 1; }
    protected int shared() { return 1; }
}
//- /b/Tool.java
package b;

class Tool {
    static int format(String s, int n) { return n; }
    static String size() { return ""; }
}
//- /b/Use.java
package b;

import static b.Tool.format;
import static b.Tool.size;

import a.Base;

class Use {
    static int init() { return 1; }

    class Inner extends Base {
        int all() { return init() + format("a", 1) + size().length() + shared(); }
    }

    Object anonymous = new Base() {
        int all() { return init() + format("a", 1) + shared(); }
    };
}

class Missing extends Base {
    void call() { /*@not_inherited*/init(); }
}
//- /a/Behind.java
package a;

import static a.Names.format;

class Names { static int format(String s) { return 1; } }

// `Base.init` and `Base.format` do not get past `b.Gate`, although this is their package again
class Behind {
    static int init() { return 1; }

    static class Inner extends b.Gate {
        int all() { return init() + format("a"); }
    }
}
//- /b/Gate.java
package b;

public class Gate extends a.Base {
    private void init() { }
    private String format(String s) { return s; }
}
//- /lombok/Getter.java
package lombok;
public @interface Getter { AccessLevel value() default AccessLevel.PUBLIC; }
//- /lombok/AccessLevel.java
package lombok;
public enum AccessLevel { PUBLIC, PACKAGE }
//- /a/Generated.java
package a;

import lombok.AccessLevel;
import lombok.Getter;

public class Generated {
    @Getter(AccessLevel.PACKAGE) int value;
    void hidden() { }
}
//- /b/UsesGenerated.java
package b;

class UsesGenerated extends a.Generated {
    void call() {
        /*@generated*/getValue();
        /*@beside_generated*/hidden();
    }
}
//? diag unresolved-method not_inherited
//? diag inaccessible-member generated
//? diag inaccessible-member beside_generated
//? diag exact
