//- /lombok.config
lombok.getter.noIsPrefix = true
//- /app/legacy/lombok.config
clear lombok.getter.noIsPrefix
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /app/Configured.java
package app;
import lombok.Getter;
import lombok.Setter;
import lombok.With;
import lombok.AllArgsConstructor;
@Getter @Setter @With @AllArgsConstructor
public class Configured {
    private boolean /*@configured_field*/isReady;
    private boolean /*@enabled_field*/enabled;
}
//- /app/legacy/Legacy.java
package app.legacy;
import lombok.Getter;
import lombok.Setter;
import lombok.With;
import lombok.AllArgsConstructor;
@Getter @Setter @With @AllArgsConstructor
public class Legacy {
    private boolean /*@legacy_field*/isReady;
}
//- /app/Use.java
package app;
import app.legacy.Legacy;
class Use {
    void run(Configured configured, Legacy legacy) {
        configured./*@configured*/getIsReady();
        configured.setIsReady(true);
        configured.withIsReady(false);
        configured.getEnabled();
        configured.setEnabled(true);
        configured.withEnabled(false);
        legacy./*@legacy*/isReady();
        legacy.setReady(true);
        legacy./*@with*/withReady(false);
    }
}
//? diag exact
//? complete configured has getIsReady setIsReady withIsReady
//? complete configured lacks isReady setReady withReady
//? complete legacy has isReady setReady withReady
//? complete legacy lacks getIsReady setIsReady withIsReady
//? rename configured_field isActive ; has "private boolean isActive;" ; has "configured.getIsActive()" ; has "configured.setIsActive(true)" ; has "configured.withIsActive(false)"
//? rename enabled_field isActive ; has "private boolean isActive;" ; has "configured.getIsActive()" ; has "configured.setIsActive(true)" ; has "configured.withIsActive(false)"
//? rename legacy_field isActive ; has "private boolean isActive;" ; has "legacy.isActive()" ; has "legacy.setActive(true)" ; has "legacy.withActive(false)"
//? rename configured getIsActive ; has "private boolean isActive;" ; has "configured.getIsActive()" ; has "configured.setIsActive(true)" ; has "configured.withIsActive(false)"
//? rename with withActive ; has "private boolean isActive;" ; has "legacy.isActive()" ; has "legacy.setActive(true)" ; has "legacy.withActive(false)"
