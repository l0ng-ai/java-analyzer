import java.io.StringReader;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.function.Supplier;

class Resources {
    void fail() {
        try (StringReader /*@only*/reader) {
        }
        try (final StringReader /*@first*/reader; StringReader next = new StringReader("")) {
        }
        try (StringReader next = new StringReader(""); StringReader /*@last*/reader;) {
        }
    }

    void accepted(StringReader open) {
        try (open) {
        }
        try (StringReader reader = open; var next = new StringReader("")) {
        }
        try (var _ = new StringReader("")) {
        }
    }
}

class TypeArguments extends ArrayList/*@superclass*/<> {
    List/*@field*/<> field;
    Map<String, List/*@nested*/<>> nested;
    Supplier<List<String>> reference = ArrayList/*@reference*/<>::new;

    List/*@result*/<> fail(List/*@param*/<> param, Object value) {
        this./*@witness*/<>hashCode();
        return (List/*@cast*/<>) value;
    }

    Map<String, List<String>> accepted() {
        List<String> list = new ArrayList<>();
        list = new ArrayList< >() {};
        return new java.util.HashMap<>(Map.of("", list));
    }
}

class TypeParameters/*@class*/<> {
    /*@method*/<> void fail() {
    }

    <T> void accepted() {
    }
}
//? diag invalid-declaration only
//? diag invalid-declaration first
//? diag invalid-declaration last
//? diag invalid-declaration superclass
//? diag invalid-declaration field
//? diag invalid-declaration nested
//? diag invalid-declaration reference
//? diag invalid-declaration result
//? diag invalid-declaration param
//? diag invalid-declaration witness
//? diag invalid-declaration cast
//? diag invalid-declaration class
//? diag invalid-declaration method
//? diag exact
