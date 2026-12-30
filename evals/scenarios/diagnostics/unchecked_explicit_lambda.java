import java.util.List;
import java.util.function.Consumer;
import java.util.function.BiConsumer;
class Main {
    static void take(List<String> v) {}
    void explicit() {
        Consumer<List> first = (List raw) -> {
            raw./*@add_first*/add("x");
            List<String> copy = /*@copy*/raw;
            /*@call*/take(/*@argument*/raw);
        };
        BiConsumer<List, List<String>> second = (List raw, List<String> typed) -> {
            typed = /*@assignment*/raw;
            raw./*@add_second*/add("y");
        };
        Consumer<List<String>> typed = (List<String> values) -> values.add("safe");
        Consumer<List<?>> wildcard = (List<?> values) -> { List<?> same = values; values.size(); };
        Consumer<List> rawSafe = (List values) -> { List<?> same = values; values.size(); };
        Consumer<? super List> ground = (List raw) -> raw./*@ground*/add("ground");
        Consumer<List> implicit = raw -> raw.add("implicit");
        Consumer<List> inferred = (var raw) -> raw.add("var");
        @SuppressWarnings("unchecked") Consumer<List> suppressed = (List raw) -> raw.add("suppressed");
    }
    @SuppressWarnings("unchecked")
    void methodSuppressed() {
        Consumer<List> suppressed = (List raw) -> { raw.add("x"); List<String> copy=raw; };
    }
    void parameterSuppression() {
        Consumer<List> p = (@SuppressWarnings("unchecked") List raw) -> raw./*@parameter_annotation*/add("param");
    }
    void nested() {
        Consumer<List> c = (List raw) -> {
            Runnable nested = () -> raw./*@nested*/add("nested");
        };
    }
}

//? diag unchecked add_first
//? diag unchecked copy
//? diag unchecked call
//? diag unchecked argument
//? diag unchecked assignment
//? diag unchecked add_second
//? diag unchecked ground
//? diag unchecked parameter_annotation
//? diag unchecked nested
//? diag only unchecked
//? diag none
