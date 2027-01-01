//? module first lib:v1
//? module second lib:v2
//- /v1/org/slf4j/Logger.java lib:v1
package org.slf4j;
public interface Logger {
    void info(String format, Object arg);
    void info(String format, Object... arguments);
}
//- /v1/net/logstash/logback/argument/StructuredArgument.java lib:v1
package net.logstash.logback.argument;
public interface StructuredArgument {}
//- /v2/org/slf4j/Logger.java lib:v2
package org.slf4j;
public interface Logger {
    void info(String format, Object arg);
    void info(String format, Object... arguments);
}
//- /v2/net/logstash/logback/argument/StructuredArgument.java lib:v2
package net.logstash.logback.argument;
public interface StructuredArgument {}
//- /first/src/main/java/demo/first/Use.java module:first
package demo.first;

import net.logstash.logback.argument.StructuredArgument;
import org.slf4j.Logger;

class Use {
    void run(Logger log, String name, StructuredArgument id) {
        log.info("user {}", name);
        log.info("user", id);
        log.info(/*@firstLost*/"user", name);
    }
}
//- /second/src/main/java/demo/second/Use.java module:second
package demo.second;

import net.logstash.logback.argument.StructuredArgument;
import org.slf4j.Logger;

class Use {
    void run(Logger log, String name, StructuredArgument id) {
        log.info("user {}", name);
        log.info("user", id);
        log.info(/*@secondLost*/"user", name);
    }
}
//? diag log-placeholder-mismatch firstLost
//? diag log-placeholder-mismatch secondLost
//? diag only log-placeholder-mismatch
