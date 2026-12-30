//- /lombok.config
lombok.noArgsConstructor.extraPrivate = true
//- /app/legacy/lombok.config
clear lombok.noArgsConstructor.extraPrivate
//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
//- /lombok/Value.java
package lombok;
public @interface Value { String staticConstructor() default ""; }
//- /app/Configured.java
package app;
import lombok.Data;
@Data
public class /*@configured*/Configured {
    private final int number;
    public static Configured empty() {
        return new /*@extra*/Configured();
    }
    public static Configured nonzero() {
        return new /*@ordinary*/Configured(7);
    }
}
//- /app/Immutable.java
package app;
import lombok.Value;
@Value
public class /*@immutable*/Immutable {
    String value;
    static Immutable empty() {
        return new /*@extra_value*/Immutable();
    }
}
//- /app/Mutable.java
package app;
import lombok.Data;
@Data
public class Mutable {
    int number;
    static Mutable empty() {
        return new /*@mutable_ctor*/Mutable();
    }
}
//- /app/legacy/Legacy.java
package app.legacy;
import lombok.Data;
@Data
public class Legacy {
    final int number;
    static Legacy nonzero() {
        return new /*@legacy_ctor*/Legacy(8);
    }
}
//? diag exact
//? hover extra ~ "private Configured()"
//? hover ordinary ~ "public Configured(int number)"
//? hover extra_value ~ "private Immutable()"
//? hover mutable_ctor ~ "public Mutable()"
//? hover legacy_ctor ~ "public Legacy(int number)"
//? def extra -> configured
//? def extra_value -> immutable
