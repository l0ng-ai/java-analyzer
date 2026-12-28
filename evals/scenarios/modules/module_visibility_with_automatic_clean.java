//- /app/module-info.java
module m.app { requires lib; requires m.core; requires java.sql; }
//- /app/app/Main.java
package app;
import auto.api.One;
import java.sql.Connection;
import core.api.Api;
class Main {
    One one;
    Connection sql;
    Api api;
    java.util.List<String> list;
}
//- /core/module-info.java module:core
module m.core { exports core.api; }
//- /core/core/api/Api.java module:core
package core.api;
public class Api {}
//- /auto/api/One.java lib:auto
package auto.api;
public class One {}
//? module app core lib:auto
//? module core
//? diag none
