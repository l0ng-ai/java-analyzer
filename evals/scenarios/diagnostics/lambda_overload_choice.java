import java.io.IOException;
import java.util.List;
import java.util.function.Function;
import java.util.function.Supplier;

/** Which overload a call with a typed lambda or a method reference picks (JLS 15.12.2.2, 15.12.2.5). */
class LambdaOverloadChoice {
    interface OnNumber { boolean run(Integer n); }
    interface OnText { boolean test(String s); }
    interface GenericNumber { <T extends Number> boolean run(T n); }
    interface GenericText { <T> boolean run(String s); }
    interface ToNumber { Number run(String s); }
    interface ToInteger { Integer run(String s); }
    interface ToLong { long run(String s); }
    interface Act { void run(String s); }
    interface Check { boolean run(String s); }
    interface ToInt { int run(String s); }
    interface Taker<T> { void take(List<T> items); }
    interface TakerChild<T> extends Taker<T> { }

    // The declared parameter types decide, also before a phase with boxing or varargs
    static int pick(OnNumber f) { return 1; }
    static String pick(OnText f, int... rest) { return ""; }
    static int boxed(OnNumber f, int i) { return 1; }
    static String boxed(OnText f, Integer i) { return ""; }
    String byParameter = pick((String x) -> true);
    String byParameterBoxed = boxed((String x) -> x.isEmpty(), 1);
    int byParameterError = /*@byParameter*/pick((String x) -> true);

    // A lambda cannot implement a generic method; a method reference must accept its type variables
    static int generic(GenericText f) { return 1; }
    static String generic(OnText f, int... rest) { return ""; }
    static int genericRef(GenericNumber f) { return 1; }
    static String genericRef(OnText f) { return ""; }
    String notGeneric = generic((String s) -> true);
    String notGenericRef = genericRef(String::isBlank);

    // The same parameters: the more specific result wins
    static int result(ToNumber f) throws IOException { return 1; }
    static String result(ToInteger f) { return ""; }
    static Integer length(String s) { return s.length(); }
    String byResultRef = result(LambdaOverloadChoice::length);
    String byResult = result((String s) -> length(s));
    String byOverloadedBody = result((String s) -> Integer.valueOf(1));
    int byOverloadedBodyError = /*@byOverloadedBody*/result((String s) -> Integer.valueOf(1));

    // The result of a generic method is not known here, so neither are the overload and its exceptions
    static <T> T same(T value) { return value; }
    String byUnknownResult = result((String s) -> same(1));
    static int action(Act f) { return 1; }
    static String action(Check f) { return ""; }
    static int count(Act f) { return 1; }
    static String count(ToLong f) { return ""; }
    String boxedValueOverVoid = count(LambdaOverloadChoice::length);
    static boolean check(String s) { return s.isBlank(); }
    String valueOverVoid = action((String s) -> check(s));
    String valueOverVoidRef = action(LambdaOverloadChoice::check);

    // javac does not compare the results for a body in parentheses
    static int parens(ToInt f) { return 1; }
    static String parens(ToInteger f) { return ""; }
    int plainBody = parens((String s) -> s.length());
    String bodyInParens = parens((String s) -> (s.length()));

    // The function type of a raw interface is erased
    Taker raw = (List items) -> { };
    TakerChild inheritedRaw = (List items) -> { };

    void names(String text) {
        action((String /*@duplicate*/text) -> { });
        byName((String /*@duplicateExpression*/text) -> 1);
    }
    static void byName(ToInt f) { }

    // The result of the body is known once its parameters are
    static int body(Function<String, Integer> f) { return 1; }
    static String body(ToNumber f, int... rest) { return ""; }
    int byBody = body((String s) -> length(s));

    // No overload takes the lambda
    static void none(OnNumber f) {}
    static void none(OnText f) {}
    void noOverload() {
        /*@noOverload*/none((Object x) -> true);
        none((String x) -> true);
        none((Integer x) -> true);
    }
}
//? diag type-mismatch byParameter
//? diag type-mismatch byOverloadedBody
//? diag argument-mismatch noOverload
//? diag duplicate-variable duplicate
//? diag duplicate-variable duplicateExpression
//? diag exact
