//- /app/module-info.java
module m.app { requires lib; requires m.core; }
//- /app/app/Main.java
package app;
import /*@not_read_import*/other.api.Other;
import /*@hidden_import*/core.internal.Hidden;
import /*@jdk_import*/java.sql.Connection;
class Main {
    /*@not_read*/other.api.Other bad;
    /*@hidden*/core.internal.Hidden hidden;
    /*@jdk*/java.sql.Connection sql;
    core.api.Api api;
    auto.api.One one;
    java.util.List<String> list;
}
//- /core/module-info.java module:core
module m.core { exports core.api; }
//- /core/core/api/Api.java module:core
package core.api;
public class Api {}
//- /core/core/internal/Hidden.java module:core
package core.internal;
public class Hidden {}
//- /other/module-info.java module:other
module m.other { exports other.api; }
//- /other/other/api/Other.java module:other
package other.api;
public class Other {}
//- /auto/api/One.java lib:auto
package auto.api;
public class One {}
//? module app core other lib:auto
//? module core
//? module other
//? diag inaccessible-member not_read_import
//? diag inaccessible-member hidden_import
//? diag inaccessible-member jdk_import
//? diag inaccessible-member not_read
//? diag inaccessible-member hidden
//? diag inaccessible-member jdk
//? diag exact
