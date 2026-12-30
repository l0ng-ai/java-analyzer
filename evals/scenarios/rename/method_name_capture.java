//- /lib/Tools.java
package lib;

public class Tools {
    public static String /*@tool*/tool(int n) { return "tool"; }
    public static String copy(int n) { return "copy"; }
}

//- /lib/Shared.java
package lib;

public class Shared extends SharedBase {}

class SharedBase {
    public static String fromBase(int n) { return "fromBase"; }
}

//- /app/Main.java
package app;

import static lib.Shared.fromBase;
import static lib.Tools.copy;
import static lib.Tools.tool;

import java.util.ArrayList;
import java.util.List;

class Base {
    String /*@inherited*/inherited(int n) { return "inherited"; }
    private String hidden() { return "hidden"; }
}

class Main {
    String /*@run*/run(int n) { return "run"; }
    static String /*@make*/make(int n) { return "make"; }
    String show(int n) { return "show"; }
    static String print(int n) { return "print"; }
    String own() { return run(1) + this.run(2) + make(3) + tool(4); }

    class Inner extends Base {
        String /*@inner*/inner(int n) { return "inner"; }
        String go() { return "go"; }
        String use() { return run(1) + make(2) + Main.this.run(3) + go(); }
        String outer() { return show(1) + print(2) + copy(3); }
        String lambda() { java.util.function.IntFunction<String> f = n -> run(n); return f.apply(1); }
    }

    class Imported {
        String /*@imported*/imported(int n) { return "imported"; }
        String use() { return fromBase(1); }
    }

    class Plain extends Base {
        String use() { return run(1) + show(2); }
    }

    List<String> diamond() {
        return new ArrayList<>() {
            private String go() { return "go"; }
            @Override public String toString() { return run(5); }
        };
    }

    Object anonymous() {
        return new Object() {
            String /*@nameless*/nameless(int n) { return "nameless"; }
            Object nested() {
                return new Object() {
                    String go() { return "go"; }
                    @Override public String toString() { return nameless(1); }
                };
            }
        };
    }

    static class Handler {
        String /*@handle*/handle(int n) { return "handle"; }
    }

    List<String> declaredByDiamond() {
        return new ArrayList<>() {
            private String secret(int n) { return "secret"; }
            @Override public String toString() {
                return new Handler() {
                    @Override public String toString() { return secret(1); }
                }.toString();
            }
        };
    }

    class Obscured {
        String /*@obscured*/obscured(int n) { return "obscured"; }
        String field(Object Main) { return print(1); }
        String imported(Object lib) { return copy(1); }
    }

    record Point(int /*@x*/x) {
        class Reader {
            int width() { return 7; }
        }
        int read() {
            return new Object() {
                int width() { return 7; }
                int get() { return x(); }
            }.get();
        }
    }

    public static void main(String[] args) {
        Main main = new Main();
        Inner inner = main.new Inner();
        System.out.println(main.own() + inner.use() + inner.outer() + inner.lambda() + inner.inner(1)
            + main.new Plain().use() + main.diamond() + new Point(3).read() + inner.inherited(1));
    }
}
//? rename run go ; has "String use() { return Main.this.go(1) + make(2) + Main.this.go(3) + go(); }" ; has "n -> Main.this.go(n)" ; has "return go(1) + this.go(2) + make(3) + tool(4);" ; has "String use() { return go(1) + show(2); }" ; has "toString() { return Main.this.go(5); }"
//? rename make go ; has "return run(1) + Main.go(2) + Main.this.run(3) + go();" ; has "return run(1) + this.run(2) + go(3) + tool(4);"
//? rename run hidden ; has "String use() { return hidden(1) + make(2) + Main.this.hidden(3) + go(); }"
//? rename run wait ; has "String use() { return Main.this.wait(1) + make(2) + Main.this.wait(3) + go(); }"
//? rename inner show ; has "return Main.this.show(1) + print(2) + copy(3);"
//? rename inner print ; has "return show(1) + Main.print(2) + copy(3);"
//? rename inner copy ; has "return show(1) + print(2) + lib.Tools.copy(3);"
//? rename inherited show ; has "return Main.this.show(1) + print(2) + copy(3);" ; has "String use() { return run(1) + Main.this.show(2); }"
//? rename tool make ; has "+ make(3) + lib.Tools.make(4);"
//? rename run other ; has "return other(1) + make(2) + Main.this.other(3) + go();" ; has "return other(5);"
//? rename imported fromBase ; fails
//? rename nameless go ; fails
//? rename handle secret ; fails
//? rename obscured print ; has "String field(Object Main) { return app.Main.print(1); }"
//? rename obscured copy ; fails
//? rename x width ; has "return Point.this.width();"
