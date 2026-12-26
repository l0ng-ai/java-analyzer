import java.util.List;

interface Task { void run(); }
interface Idle extends Task { default void run() { } }
interface Again extends Idle { void run(); }
interface Typed { void take(List<String> items); }
interface Raw { void take(List items); }
interface Generic { <T> void take(T item); }
interface Plain { void take(Object item); }

// Task.run is overridden in Idle, in either order
@FunctionalInterface interface TaskFirst extends Task, Idle { int size(); }
@FunctionalInterface interface IdleFirst extends Idle, Task { int size(); }
@FunctionalInterface interface DeclaredAgain extends Idle, Again { }
@FunctionalInterface interface RawDefault extends Typed { default void take(List items) { } int size(); }
@FunctionalInterface interface RawAndTyped extends Typed, Raw { }
@FunctionalInterface interface GenericAndPlain extends Generic, Plain { }
@FunctionalInterface interface Redeclared extends Idle { void run(); }

interface Sink<T> { <U extends T> void put(U item); }
@FunctionalInterface interface NumberSink extends Sink<Number> { default <V extends Number> void put(V item) { } int size(); }
interface TextResult { String take(List<String> items); }
interface NumberResult { Integer take(List items); }

interface Make { <T> T make(); }
interface MakeObject { Object make(); }
interface MakeText { String make(); }
@FunctionalInterface interface MakeAny extends Make, MakeObject { }
@FunctionalInterface interface MakeSpecific extends MakeObject, MakeText { }
interface Bounded<T> { <V extends T> V make(); }
interface MakeNumber { Number make(); }
@FunctionalInterface interface MakeBounded extends MakeNumber, Bounded<Number> { }
interface MakeWord { String make(); }
interface MakeTyped { <T extends CharSequence> T make(); }
/*@variable_result*/@FunctionalInterface interface MakeUnrelated extends MakeWord, MakeTyped { }
interface Self { <T extends Comparable<T>> void take(T item); }
interface ObjectSelf { <T extends Object & Comparable<T>> void take(T item); }
/*@object_bound*/@FunctionalInterface interface OtherBounds extends Self, ObjectSelf { }
interface Both { <T extends Number & Runnable & Cloneable> void take(T item); }
@FunctionalInterface interface BoundsReordered extends Both { default <T extends Number & Cloneable & Runnable> void take(T item) { } int size(); }
interface Read { <T extends Number> int read(T value); }
interface ReadDefault extends Read { default <N extends Number> int read(N value) { return 0; } }
/*@all_default*/@FunctionalInterface interface AllDefault extends Read, ReadDefault { }

/*@result_clash*/@FunctionalInterface interface ResultClash extends NumberResult, TextResult { }
/*@sealed*/@FunctionalInterface sealed interface Closed extends Typed { default void take(List items) { } int size(); }
final class OnlyClosed implements Closed { public int size() { return 1; } }
@FunctionalInterface interface OverloadsEquals { boolean equals(String other); boolean equals(Object other); }
@FunctionalInterface interface BoundEquals<T extends Number> { boolean equals(T other); }
/*@two_equals*/@FunctionalInterface interface TwoEquals { boolean equals(String other); boolean equals(int other); }
/*@only_object*/@FunctionalInterface interface OnlyObject { boolean equals(Object other); int hashCode(); }
/*@private_default*/@FunctionalInterface interface PrivateMethod extends Task { private void run(int n) { } int size(); }

class Uses {
    TaskFirst taskFirst = () -> 1;
    RawDefault rawDefault = () -> 1;
    RawAndTyped rawAndTyped = items -> items.size();
    GenericAndPlain genericAndPlain = item -> item.hashCode();
    OverloadsEquals overloadsEquals = other -> other.isEmpty();
    BoundEquals<Integer> boundEquals = other -> other > 1;
    DeclaredAgain declaredAgain = () -> { };
    Redeclared redeclared = () -> { };
    MakeAny makeAny = () -> "";
    MakeBounded makeBounded = () -> 1;
    BoundsReordered boundsReordered = () -> 1;
    int length = ((MakeSpecific) () -> "").make().length();

    @FunctionalInterface interface Member extends Typed, Raw { }
    Member member = items -> items.size();

    void local() {
        @FunctionalInterface interface Local extends Task, Idle { int size(); }
        Local local = () -> 1;
        /*@local_two*/@FunctionalInterface interface LocalTwo extends Task { int size(); }
    }

    Object anonymous = new Object() {
        interface InAnonymous extends Idle, Task { int size(); }
        InAnonymous inAnonymous = () -> 1;
    };
}

enum Constants {
    ONE {
        interface InConstant extends Generic, Plain { }
        InConstant inConstant = item -> item.hashCode();
    }
}
//? diag functional-interface all_default
//? diag functional-interface result_clash
//? diag functional-interface variable_result
//? diag functional-interface object_bound
//? diag functional-interface sealed
//? diag functional-interface two_equals
//? diag functional-interface only_object
//? diag functional-interface private_default
//? diag functional-interface local_two
//? diag exact
