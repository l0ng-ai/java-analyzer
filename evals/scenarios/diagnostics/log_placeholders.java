//- /org/slf4j/Marker.java
package org.slf4j;
public interface Marker {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger {
    void info(String msg);
    void info(String format, Object arg);
    void info(String format, Object arg1, Object arg2);
    void info(String format, Object... arguments);
    void info(String msg, Throwable t);
    void warn(Marker marker, String format, Object arg);
}
//- /shaded/org/slf4j/Logger.java
package shaded.org.slf4j;
public interface Logger {
    void info(String format, Object arg);
}
//- /Main.java
import org.slf4j.Logger;
import org.slf4j.Marker;

class Main {
    static final String TEMPLATE = "user {} logged in from {}";

    void run(Logger log, Marker marker, shaded.org.slf4j.Logger shaded, String name, int port, Exception e, Object[] values) {
        log.info("user {} on {}", name, port);
        log.info(/*@none*/"user: ", name);
        log.info(/*@typo*/"user {] on {}", name, port);
        log.info(/*@no_value*/"user {}");
        log.info(/*@constant*/TEMPLATE, name);
        log.warn(marker, /*@marker*/"user", name);
        log.info("failed", e);
        log.info("failed for {}", name, e);
        log.info(/*@lost*/"failed", name, e);
        log.info("user {} on {}", values);
        log.info("user " + name, port);
        log.info(/*@escaped*/"set \\{}", name);
        shaded.info("user: ", name);
    }
}
//? diag log-placeholder-mismatch none
//? diag log-placeholder-mismatch typo
//? diag log-placeholder-mismatch no_value
//? diag log-placeholder-mismatch constant
//? diag log-placeholder-mismatch marker
//? diag log-placeholder-mismatch lost
//? diag log-placeholder-mismatch escaped
//? diag only log-placeholder-mismatch
