//- /lib/Tools.java
package lib;

public class Tools {
    public static String /*@tool*/tool(int n) { return "tool"; }
    public static String /*@free*/free(int n) { return "free"; }
}

//- /lib/Other.java
package lib;

public class Other {
    public static String make(int n) { return "other"; }
    static String unseen(int n) { return "unseen"; }
}

//- /app/Shadowing.java
package app;

import static lib.Tools.tool;
import static lib.Other.*;

class Shadowing {
    String use() { return tool(1) + make(2); }
}

//- /app/Shadowed.java
package app;

import static lib.Tools.*;
import static lib.Other.make;

class Shadowed {
    String use() { return tool(3) + make(4); }
}

//- /app/Both.java
package app;

import static lib.Tools.*;
import static lib.Other.*;

class Both {
    String use() { return tool(5) + m\u0061ke(6); }
}

//- /app/Escaped.java
package app;

class EscapedBase {
    String /*@run*/run(int n) { return "run"; }
}

//- /app/EscapedUse.java
package app;

class EscapedUse {
    String g\u006f(int n) { return "go"; }
    class Inner extends EscapedBase {
        String use() { return g\u006f(7); }
    }
}

//- /app/Local.java
package app;

class Local {
    static String /*@local*/local(int n) { return "local"; }
}

//- /app/InDiamond.java
package app;

import static app.Local.local;

import java.util.ArrayList;
import java.util.List;

class InDiamond {
    List<String> list() {
        return new ArrayList<>() {
            private String near() { return "near"; }
            @Override public String toString() { return local(8); }
        };
    }
}
//? rename tool unseen ; has "return unseen(1) + make(2);" ; has "return unseen(5) + m\\u0061ke(6);"
//? rename local near ; has "return Local.near(8);"
//? rename tool make ; has "return make(1) + lib.Other.make(2);" ; has "return lib.Tools.make(3) + make(4);" ; has "return lib.Tools.make(5) + lib.Other.make(6);"
//? rename free make ; has "return tool(1) + make(2);" ; has "return tool(3) + make(4);" ; has "return tool(5) + lib.Other.make(6);"
//? rename run go ; has "return EscapedUse.this.go(7);"
