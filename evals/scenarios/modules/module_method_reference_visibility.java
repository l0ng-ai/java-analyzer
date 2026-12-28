//- /app/src/main/java/app/Main.java
package app; import core.api.Api;
class Main {
 static int inc(int x) { return x + 1; }
 int dec(int x) { return x - 1; }
 void f(Api api) {
  api.hidden(/*@static*/Main::inc);
  api.hidden(/*@bound*/this::dec);
  api.supply(/*@ctor*/StringBuilder::new);
  api.list(/*@varargs*/Main::inc);
  api.generic(/*@generic*/String::length);
  api.hidden(/*@lambda*/x -> x + 1);
  api.exposed(Main::inc);
 }
}
//- /app/src/main/java/module-info.java
module m.app { requires m.core; }
//- /core/src/main/java/core/api/Api.java module:core
package core.api;
public class Api {
 public void hidden(core.internal.Fn f) {}
 public void exposed(Fn f) {}
 public void supply(core.internal.Make f) {}
 public void list(core.internal.Fn... f) {}
 public void generic(core.internal.Gen<String> f) {}
}
//- /core/src/main/java/core/api/Fn.java module:core
package core.api; public interface Fn { int f(int x); }
//- /core/src/main/java/core/internal/Fn.java module:core
package core.internal; public interface Fn { int f(int x); }
//- /core/src/main/java/core/internal/Gen.java module:core
package core.internal; public interface Gen<T> { int f(T s); }
//- /core/src/main/java/core/internal/Make.java module:core
package core.internal; public interface Make { StringBuilder create(); }
//- /core/src/main/java/module-info.java module:core
module m.core { exports core.api; }
//? module app core
//? module core
//? diag inaccessible-member static
//? diag inaccessible-member bound
//? diag inaccessible-member ctor
//? diag inaccessible-member varargs
//? diag inaccessible-member generic
//? diag inaccessible-member lambda
//? diag exact
