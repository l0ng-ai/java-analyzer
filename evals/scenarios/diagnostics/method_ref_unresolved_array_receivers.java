import java.util.List;
import java.util.function.Consumer;
import java.util.function.Function;
import java.util.function.IntFunction;
import java.util.function.Supplier;

class Refs<T extends Number> {
    int[] field;

    String[] fail(List<String> list, String[] array, Object object) {
        IntFunction<String[]> onType = String[]::/*@type*/news;
        IntFunction<int[][]> onPrimitiveArray = int[][]::/*@primitiveArray*/news;
        Function<T[], Object> onVariableArray = T[]::/*@variableArray*/copy;
        Function<List<String>[], Object> onGenericArray = List<String>[]::/*@genericArray*/copy;
        Supplier<Object> onArray = array::/*@array*/length;
        Supplier<Object> onField = this.field::/*@field*/copy;
        Supplier<Object> onNew = new int[0]::/*@new*/copy;
        Supplier<Object> onCast = ((String[]) object)::/*@cast*/copy;
        return list.stream().toArray(String[]::/*@argument*/news);
    }

    String[] accepted(List<String> list, String[] array, T number) {
        IntFunction<String[]> onType = String[]::new;
        IntFunction<int[][]> onPrimitiveArray = int[][]::new;
        Function<T[], Object> onVariableArray = T[]::clone;
        Function<int[], Integer> onHash = int[]::hashCode;
        Supplier<String[]> onArray = array::clone;
        Supplier<Class<?>> onClass = array::getClass;
        Consumer<Object> onEquals = array::equals;
        Function<T, Integer> onVariable = T::intValue;
        Supplier<Integer> onNumber = number::intValue;
        return list.stream().toArray(String[]::new);
    }
}
//? diag unresolved-method type
//? diag unresolved-method primitiveArray
//? diag unresolved-method variableArray
//? diag unresolved-method genericArray
//? diag unresolved-method array
//? diag unresolved-method field
//? diag unresolved-method new
//? diag unresolved-method cast
//? diag unresolved-method argument
//? diag only unresolved-method
//? diag exact
