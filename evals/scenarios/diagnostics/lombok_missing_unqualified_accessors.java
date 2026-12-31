//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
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
public @interface AllArgsConstructor { String staticName() default ""; }
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { String[] prefix() default {}; boolean fluent() default false; }
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /app/Calls.java
package app;

@lombok.Data class DataCall {
    private int kept;
    void f() { getKept(); /*@data*/getRemoved(); }
    void q(DataCall other) { other.getKept(); other./*@qualified*/getRemoved(); }
}
@lombok.Getter class ReadCall {
    private int kept;
    void f() { getKept(); /*@getter*/getGone(); }
    class Inner { void f() { getKept(); /*@outer*/getLost(); } }
}
class Sub extends ReadCall {
    void f() { getKept(); /*@inherited*/getDeleted(); }
}
@lombok.Setter class WriteCall {
    private int kept;
    void f() { setKept(1); /*@setter*/setGone(1); }
}
@lombok.Getter class BooleanCall {
    private boolean kept;
    void f() { isKept(); /*@boolean*/isGone(); }
}
@lombok.With @lombok.AllArgsConstructor class WithCall {
    private final int kept;
    void f() { withKept(1); /*@with*/withGone(1); }
}
@lombok.Getter @lombok.experimental.Accessors(prefix = "m") class PrefixCall {
    private int mKept;
    void f() { getKept(); /*@prefix*/getGone(); }
}
@lombok.Getter @lombok.experimental.Accessors(fluent = true) class FluentControl {
    private int getKept;
    void f() { getKept(); }
}
@lombok.Data(staticConstructor = "getFactory") class FactoryControl {
    private final int kept;
    void f() { getFactory(1); getKept(); }
}
class DelegateControl {
    interface Methods { int getDelegated(); }
    @lombok.experimental.Delegate Methods value;
    void f() { getDelegated(); }
}
@lombok.Getter class NoPrefixCall {
    private int possiblePrefixRemoved;
    void f() { /*@no_prefix*/getRemoved(); /*@ordinary*/missingOrdinary(); }
}
//? diag unresolved-method data
//? diag unresolved-method qualified
//? diag unresolved-method getter
//? diag unresolved-method outer
//? diag unresolved-method inherited
//? diag unresolved-method setter
//? diag unresolved-method boolean
//? diag unresolved-method with
//? diag unresolved-method prefix
//? diag unresolved-method no_prefix
//? diag unresolved-method ordinary
//? diag exact
