import java.util.ArrayList;
import java.util.List;
class Main {
    static void inspect(Object object, List rawArg) {
        var raw = new ArrayList();
        raw./*@raw_call*/add("x");
        List<String> typed = /*@raw_conversion*/raw;
        var castRaw = (List) object;
        castRaw./*@cast_call*/add("y");
        List<String> castTyped = /*@cast_conversion*/castRaw;
        var typedLocal = new ArrayList<String>();
        typedLocal = /*@typed_assignment*/raw;
        var typedCast = (/*@explicit_cast*/List<String>) object;
        typedCast = /*@cast_assignment*/castRaw;
        var diamond = new ArrayList<>();
        diamond.add("z");
        var typedSafe = new ArrayList<String>();
        typedSafe.add("z");
        List<?> wildcard = raw;
        var escape = (List<?>) object;
        escape.size();
        var anonymous = new ArrayList() {};
        var inferred = rawArg;
        var shadow = new ArrayList<String>();
        shadow.clear();
    }
}

//? diag unchecked raw_call
//? diag unchecked raw_conversion
//? diag unchecked cast_call
//? diag unchecked cast_conversion
//? diag unchecked typed_assignment
//? diag unchecked explicit_cast
//? diag unchecked cast_assignment
//? diag only unchecked
//? diag none
