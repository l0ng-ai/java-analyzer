//- /app/module-info.java
module m.app { requires lib; }
//- /app/app/Main.java
package app;
class Main { other.api.Other value; }
//- /other/module-info.java module:other
module m.other { exports other.api; }
//- /other/other/api/Other.java module:other
package other.api;
public class Other {}
//- /unrelated/unrelated/Unused.java module:unrelated
package unrelated;
public class Unused {}
//- /auto/api/One.java lib:auto
package auto.api;
public class One {}
//? module app other
//? module other
//? module unrelated lib:auto
//? diag none
