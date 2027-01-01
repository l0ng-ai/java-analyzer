//- /app/Methods.java
package app;

import java.util.BitSet;
import java.util.List;

/** 擦除后相同、但签名不同的方法没有覆写（JLS 8.4.2）：既没有实现抽象方法，又和它冲突。 */
interface Json { <T> T read(String text, Class<T> type); }

class /*@json*/WrongJson implements Json {
    @/*@json_override*/Override public <T> T /*@json_clash*/read(String text, Class<BitSet> type) { return null; }
}

class /*@plain*/PlainJson implements Json {
    public Object /*@plain_clash*/read(String text, Class<BitSet> type) { return null; }
}

class RenamedJson implements Json {
    @Override public <R> R read(String text, Class<R> type) { return null; }
}

class ErasedJson implements Json {
    @Override public Object read(String text, Class type) { return null; }
}

/** 类型参数的上界不同，也不是同一个签名（JLS 8.4.4）。 */
interface Bounded { <T extends Number> void add(List<T> items); }

class /*@bounded*/WrongBounded implements Bounded {
    public <T extends Integer> void /*@bounded_clash*/add(List<T> items) {}
}

enum /*@constant*/Kind implements Json {
    ONE;
    public <T> T /*@constant_clash*/read(String text, Class<BitSet> type) { return null; }
}
//- /app/Classes.java
package app;

import java.util.BitSet;
import java.util.List;

interface Writer<T> {
    void write(T item);
    void writeAll(List<? extends T> items);
}

class /*@single*/WrongWriter<T> implements Writer<T> {
    public void write(BitSet item) {}
    public void writeAll(List<? extends T> items) {}
}

class /*@many*/WrongBatchWriter<T> implements Writer<T> {
    public void write(T item) {}
    public void /*@many_clash*/writeAll(List<BitSet> items) {}
}

record /*@rec*/WrongRecord<T>(T value) implements Writer<String> {
    public void write(String item) {}
    public void /*@rec_clash*/writeAll(List<? extends T> items) {}
}

class RightWriter<E> implements Writer<List<E>> {
    @Override public void write(List<E> item) {}
    @Override public void writeAll(List<? extends List<E>> items) {}
}

class ErasedWriter<E extends Number> implements Writer<E> {
    @Override public void write(Number item) {}
    @Override public void writeAll(List items) {}
}

class RawWriter implements Writer {
    @Override public void write(Object item) {}
    @Override public void writeAll(List items) {}
}

/** 重载和覆写并存。 */
class OverloadedWriter<T> implements Writer<T> {
    @Override public void write(T item) {}
    public void write(BitSet item) {}
    @Override public void writeAll(List<? extends T> items) {}
}

class Outer<T> {
    class Base { void accept(List<T> items) {} }
    class Same extends Base { @Override void accept(List<T> items) {} }
    class Other extends Outer<String>.Base { @Override void accept(List<String> items) {} }
}
//- /app/Repositories.java
package app;

/** 非泛型方法等于泛型方法的擦除时也是覆写，上界是类的类型参数时按代换之后的上界擦除。 */
interface Repository<T, K> {
    <S extends T> S save(S entity);
    <S extends T, R extends S> void merge(R[] entities);
}

class Entity {}

class MemoryRepository implements Repository<Entity, Long> {
    @Override public Entity save(Entity entity) { return entity; }
    @Override public void merge(Entity[] entities) {}
}

class CachedRepository extends MemoryRepository {}
//- /app/Anonymous.java
package app;

import java.util.BitSet;
import java.util.Comparator;
import java.util.List;
import java.util.Map;

class Anonymous<T> {
    void sort(List<Map<String, T>> rows) {
        rows.sort(new /*@sorter*/Comparator<Map<String, T>>() {
            public int /*@sorter_clash*/compare(Object a, Object b) { return 0; }
        });
        rows.sort(new Comparator<Map<String, T>>() {
            @Override public int compare(Map<String, T> a, Map<String, T> b) { return 0; }
        });
        Json json = new /*@nested*/Json() {
            public <R> R /*@nested_clash*/read(String text, Class<BitSet> type) { return null; }
        };
    }
}
//- /app/Same.java
package app;

import java.util.List;
import java.util.function.Consumer;

/** 写法不同、签名相同的覆写：外层类的类型实参可以省略，`?` 的上界是类型参数声明的上界。 */
class Graph<T> {
    class Node { class Edge {} }
    abstract class Visitor { abstract void visit(Node.Edge edge); }
    class Printer extends Visitor { @Override void visit(Graph<T>.Node.Edge edge) {} }
    class Counter implements Consumer<Node.Edge> { @Override public void accept(Graph<T>.Node.Edge edge) {} }
}

class Link<X, Y extends X> {}

class Lists<X extends List<Integer>> {}

interface Linker<T extends Number> {
    void link(Link<? extends T, ?> link);
    <E> void lists(Lists<?> lists, E element);
}

class SameLinker<T extends Number> implements Linker<T> {
    @Override public void link(Link<? extends T, ? extends Number> link) {}
    @Override public <E> void lists(Lists<? extends List<? super Integer>> lists, E element) {}
}

/** 原始类型只擦除泛型类自己的成员，非泛型父类的方法照原样。 */
class Plain {
    static abstract class Base { abstract <T> void handle(T value); }
    static abstract class Generic<E> extends Base {}
    static class FromRaw extends Generic { @Override <T> void handle(T value) {} }
}
//? diag missing-implementation json
//? diag invalid-override json_override
//? diag name-clash json_clash
//? diag missing-implementation plain
//? diag name-clash plain_clash
//? diag missing-implementation bounded
//? diag name-clash bounded_clash
//? diag missing-implementation constant
//? diag name-clash constant_clash
//? diag missing-implementation single
//? diag missing-implementation many
//? diag name-clash many_clash
//? diag missing-implementation rec
//? diag name-clash rec_clash
//? diag missing-implementation sorter
//? diag name-clash sorter_clash
//? diag missing-implementation nested
//? diag name-clash nested_clash
//? diag exact
