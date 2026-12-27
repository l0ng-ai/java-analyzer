//- /lombok.config
config.stopBubbling = true
lombok.log.fieldIsStatic = false
//- /lombok/extern/java/Log.java
package lombok.extern.java;
public @interface Log {}
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /app/Instance.java
package app;
@lombok.extern.java.Log
class Instance {
    void allowed() { log.info("instance"); this.log.info("instance"); }
    static void rejected() { /*@implicit*/log.info("bad"); Instance./*@qualified*/log.info("bad"); }
    static void allowed(Instance instance) { instance.log.info("ok"); }
}
//- /app/WithData.java
package app;
@lombok.extern.java.Log @lombok.Data
class WithData {
    final String name;
    void allowed() { getLog().info("ok"); new WithData("x").getLog().info("ok"); }
    static void rejected() { /*@data_log*/log.info("bad"); }
}
//- /reset/lombok.config
clear lombok.log.fieldIsStatic
//- /reset/StaticLog.java
package reset;
@lombok.extern.java.Log
class StaticLog {
    static void allowed() { log.info("static"); StaticLog.log.info("static"); }
}
//- /explicit/lombok.config
LOMBOK.LOG.FIELDISSTATIC = TRUE
//- /explicit/StaticLog.java
package explicit;
@lombok.extern.java.Log
class StaticLog {
    static void allowed() { log.info("static"); StaticLog.log.info("static"); }
}
//- /custom/lombok.config
lombok.log.fieldName = LOGGER
//- /custom/NamedLog.java
package custom;
@lombok.extern.java.Log
class NamedLog {
    void allowed() { LOGGER.info("ok"); }
    static void rejected() { /*@custom*/LOGGER.info("bad"); }
}
//? diag static-context implicit
//? diag static-context qualified
//? diag static-context data_log
//? diag static-context custom
//? diag exact
