//- /lombok.config
import shared.config
//- /shared.config
lombok.builder.className = *Creator
lombok.fieldNameConstants.innerTypeName = Keys
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants {}
//- /app/Theme.java
package app;
import lombok.Builder;
import lombok.experimental.FieldNameConstants;
@Builder
@FieldNameConstants
public class Theme { private String name; }
//- /app/Main.java
package app;
class Main {
    Theme.ThemeCreator creator;
    Theme.Keys keys;
}
//? diag none
