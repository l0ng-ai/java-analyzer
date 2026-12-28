//- /app/module-info.java
module m.app { requires lib; requires m.core; }
//- /app/core/api/App.java
package /*@split*/core.api;
public class App {}
//- /app/auto/api/App.java
package auto.api;
public class App {}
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
//? diag split-package split
//? diag exact
