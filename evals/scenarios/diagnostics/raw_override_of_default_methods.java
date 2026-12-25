import java.util.List;

interface Left { default void add(List<String> items) { } }
interface Right { default void add(List<String> items) { } }

class Own implements Left, Right { public void add(List items) { } }
abstract class OwnAbstract implements Left, Right { public abstract void add(List items); }
interface OwnInterface extends Left, Right { default void add(List items) { } }
class FromInterface implements OwnInterface, Left, Right { }
class Base { public void add(List items) { } }
class FromBase extends Base implements Left, Right { }
// the nearest method of a class counts, not one that it overrides or does not inherit
abstract class AbstractBase { public abstract void add(List items); }
class ImplementsAbstract extends AbstractBase { public void add(List items) { } }
class BelowAbstract extends ImplementsAbstract implements Left, Right { }
class OwnBelowAbstract extends AbstractBase implements Left, Right { public void add(List items) { } }
class HidesPrivate extends PrivateBase implements Left, Right { public void add(List items) { } }
interface StaticRaw { static void add(List items) { } }
class BesideStatic extends Base implements Left, Right, StaticRaw { }
record OwnRecord(int size) implements Left, Right { public void add(List items) { } }
enum OwnEnum implements Left, Right { ONE { }, TWO; public void add(List items) { } }

// these do not override both methods
class PrivateBase { private void add(List items) { } }
class /*@private_base*/FromPrivate extends PrivateBase implements Left, Right { }
class GenericBase { public <T> void add(List<T> items) { } }
class /*@generic_base*/FromGeneric extends GenericBase implements Left, Right { }
class WildcardBase { public void add(List<?> items) { } }
class /*@wildcard_base*/FromWildcard extends WildcardBase implements Left, Right { }
interface OnlyLeft extends Left { default void add(List items) { } }
class /*@only_left*/HalfOverridden implements OnlyLeft, Right { }
interface Raw { default void add(List items) { } }
class /*@unrelated_raw*/UnrelatedRaw implements Left, Right, Raw { }
class ListBase { public void add(List<Integer> items) { } }
class GenericOnListBase<T> extends ListBase { }
class /*@raw_superclass*/FromRawSuperclass extends GenericOnListBase implements Left, Right { }
enum ConstantOnly implements Left, Right { /*@enum_constant*/ONE { public void add(List items) { } } }

class Uses {
    class Member implements Left, Right { public void add(List items) { } }

    void local() {
        class Local implements Left, Right { public void add(List items) { } }
        class /*@local*/LocalConflict implements Left, Right { }
        enum LocalEnum implements Left, Right { ONE { }; public void add(List items) { } }
        {
            class List { }
            class /*@local_type*/OtherList implements Left, Right { public void add(List items) { } }
        }
    }

    Object anonymous = new Object() {
        class InAnonymous implements Left, Right { public void add(List items) { } }
    };
}
//? diag incompatible-defaults private_base
//? diag incompatible-defaults generic_base
//? diag incompatible-defaults wildcard_base
//? diag incompatible-defaults only_left
//? diag incompatible-defaults unrelated_raw
//? diag incompatible-defaults raw_superclass
//? diag incompatible-defaults enum_constant
//? diag incompatible-defaults local
//? diag incompatible-defaults local_type
//? diag exact
