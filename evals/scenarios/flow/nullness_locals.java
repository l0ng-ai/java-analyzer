import java.lang.annotation.*;
import java.util.List;
import java.util.Objects;

@Target({ElementType.LOCAL_VARIABLE, ElementType.TYPE_USE, ElementType.METHOD, ElementType.PARAMETER})
@interface Nullable {}
@Target({ElementType.LOCAL_VARIABLE, ElementType.TYPE_USE, ElementType.METHOD, ElementType.PARAMETER})
@interface NotNull {}

class Main {
    String unknown() { return null; }
    String[] unknownArray() { return null; }
    List<String> unknownList() { return null; }
    @NotNull String known() { return ""; }
    @Nullable String maybe() { return null; }

    void nullable() {
        @Nullable String a = unknown();
        /*@direct*/a.trim();
        a = "";
        a.trim();
        a = unknown();
        /*@reassign*/a.trim();
        @Nullable var inferred = unknown();
        /*@inferred*/inferred.trim();
        @Nullable String uninitialized;
        uninitialized = unknown();
        /*@uninitialized*/uninitialized.trim();
    }

    void refinements(boolean flag) {
        @Nullable String guarded = unknown();
        if (guarded == null) return;
        guarded.trim();
        @Nullable String asserted = unknown();
        Objects.requireNonNull(asserted);
        asserted.trim();
        @Nullable String joined = unknown();
        if (joined != null) { joined.trim(); }
        /*@joined*/joined.trim();
        @Nullable String merged = unknown();
        if (flag) { merged = ""; } else { merged = ""; }
        merged.trim();
        @Nullable String literal = "";
        literal.trim();
        @Nullable String declaredNonNull = known();
        declaredNonNull.trim();
    }

    void notNull() {
        @NotNull String a = /*@init_null*/null;
        @NotNull String b = /*@init_maybe*/maybe();
        @NotNull String c;
        c = /*@assign_null*/null;
        c = "";
        c = /*@assign_maybe*/maybe();
        @NotNull String ok = unknown();
        ok = known();
    }

    void typeUse() {
        @Nullable String[] element = unknownArray();
        int n = element.length;
        String @Nullable [] container = unknownArray();
        int m = /*@array*/container.length;
        List<@Nullable String> values = unknownList();
        int count = values.size();
        @Nullable String normal = unknown(), suffix[];
        /*@multi*/normal.trim();
        suffix = unknownArray();
        int len = suffix.length;
    }

    void shadow() {
        { @Nullable String x = unknown(); /*@shadow*/x.trim(); }
        { String x = unknown(); x.trim(); }
    }
}
//? diag nullable-dereference direct
//? diag nullable-dereference reassign
//? diag nullable-dereference inferred
//? diag nullable-dereference uninitialized
//? diag nullable-dereference joined
//? diag nullable-dereference array
//? diag nullable-dereference multi
//? diag nullable-dereference shadow
//? diag only nullable-dereference
//? diag nullability-violation init_null
//? diag nullability-violation init_maybe
//? diag nullability-violation assign_null
//? diag nullability-violation assign_maybe
//? diag only nullability-violation
