//- /app/Limits.java
package app;

public class Limits {
    public static final int MAX = 10;
    public static final String Both = "";

    public static class Both {
    }
}
//- /app/Main.java
package app;

import static app.Limits.Both;
import static app.Limits.MAX;

enum Kind {
    String, Main
}

class Main {
    static class Shared {
        static final int CODE = 1;
    }

    static final Object Shared = new Object();
    Object String = null;
    Both both;

    int obscured() {
        int java = 1;
        return java;
    }

    void run(Object value) {
        run(MAX);
        run(String);
        run(Shared);
        run(Main.Shared);
        run(Main.Shared.class);
        run(Both);
        run(Kind.String);
        run(java.lang.String.class);
        Main Main = this;
        run(Main);
        switch (Kind.valueOf("Main")) {
            case String:
                break;
            case Main:
                break;
        }
    }
}
//? diag none
