//- /app/module-info.java
module m.app { requires lib; }
//- /app/app/Main.java
package app;
class Main {
    static int inc(int x) { return x + 1; }
    void f(auto.api.Api api) {
        api.setFn(Main::inc);
    }
}
//- /auto/api/Fn.java lib:auto
package auto.api;
public interface Fn { int apply(int x); }
//- /auto/api/Api.java lib:auto
package auto.api;
public class Api {
    public void setFn(Fn f) {}
}
//? module app lib:auto
//? diag none
