//- /shared/names.config
lombok.accessors.chain = true
lombok.accessors.prefix += m
//- /shared/fluent.settings
import names.config
lombok.accessors.fluent = true
//- /app/lombok.config
import ../shared/fluent.settings
//- /app/own/lombok.config
# The file's own keys win over the ones it imports, and those over outer directories
import ../../shared/names.config
lombok.accessors.fluent = false
clear lombok.accessors.chain
//- /app/last/lombok.config
# The later import wins
import ../../shared/fluent.settings
import plain.config
//- /app/last/plain.config
lombok.accessors.fluent = false
config.stopBubbling = true
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /app/Fluent.java
package app;

@lombok.Data
public class Fluent {
    private String mName;
}
//- /app/own/Own.java
package app.own;

@lombok.Data
public class Own {
    private String mName;
}
//- /app/last/Last.java
package app.last;

@lombok.Data
public class Last {
    private String mName;
}
//- /app/Main.java
package app;

import app.last.Last;
import app.own.Own;

class Main {
    String run(Fluent fluent, Own own, Last last) {
        String name = fluent.name("x")./*@fluent*/name();
        own.setName(name);
        return own./*@own*/getName() + last.setName(name)./*@last*/getName();
    }

    void missing(Fluent fluent) {
        fluent./*@missing*/nothing();
    }
}
//? complete fluent has name
//? complete fluent lacks getName mName getMName
//? complete own has getName setName
//? complete own lacks name getMName
//? complete last has getName setName
//? complete last lacks name getMName
//? diag unresolved-method missing
//? diag exact
