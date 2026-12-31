//- /app/Wildcards.java
package app;

import java.util.List;

/** `?` 的上界是类型参数声明的上界：`Job<?, ?>` 和 `Job<? extends Job, ? extends Run>` 是同一个类型。 */
class Job<J extends Job<J, R>, R extends Run<J, R>> {}

class Run<J extends Job<J, R>, R extends Run<J, R>> {}

abstract class Strategy {
    abstract void apply(Job<? extends Job, ? extends Run> job);
    abstract List<Job<?, ?>> all(List<Job<?, ?>> jobs);
}

class Simple extends Strategy {
    @Override void apply(Job<?, ?> job) {}
    @Override List<Job<? extends Job, ? extends Run>> all(List<Job<? extends Job, ? extends Run>> jobs) { return null; }
}

class Box<T extends Number> {}

abstract class Boxes { abstract void put(Box<? extends Integer> box); }

abstract class WrongBoxes extends Boxes {
    @/*@narrower*/Override void /*@clash*/put(Box<?> box) {}
}

/** `?` 和 `? extends T`、和上界是原始类型的 `? extends Comparable<String>` 都不同，下面是重载。 */
abstract class Converter<S> { Object convert(S source) { return source; } }

class ClassConverter<T> extends Converter<Class<?>> {
    T convert(Class<? extends T> type) throws Exception { return type.getDeclaredConstructor().newInstance(); }
}

class Range<C extends Comparable> {}

class Overloads {
    static String show(Object value) { return ""; }
    static int show(List<Range<?>> ranges) { return 0; }
    String use(List<Range<? extends Comparable<String>>> ranges) { return show(ranges); }
}

class Outer<T extends Number> { class Inner {} }

class Pair<K, V extends K> {}

interface Shapes {
    <V extends Outer<?>.Inner> void inner(V value);
    <V extends Pair<Number, ?>> void pair(V value);
}

class ShapesImpl implements Shapes {
    @Override public <V extends Outer<? extends Number>.Inner> void inner(V value) {}
    @Override public <V extends Pair<Number, ? extends Number>> void pair(V value) {}
}
//- /app/Raw.java
package app;

/** 经由原始类型继承的方法，签名是声明处的擦除（JLS 4.8），和子接口收窄的上界无关。 */
interface Future<V> {}

interface ProgressiveFuture<V> extends Future<V> {}

interface Listener<F extends Future<?>> { void complete(F future); }

interface ProgressiveListener<F extends ProgressiveFuture<?>> extends Listener<F> { void progress(F future); }

class RawListener implements ProgressiveListener {
    @Override public void progress(ProgressiveFuture future) {}
    @Override public void complete(Future future) {}
}

abstract class WrongRawListener implements ProgressiveListener {
    @/*@raw_narrower*/Override public void complete(ProgressiveFuture future) {}
}

interface Sink<T> { void put(T value); }

abstract class TextSink<M> implements Sink<String> { @Override public abstract void put(String value); }

class RawTextSink extends TextSink { @Override public void put(String value) {} }

class /*@unimplemented*/EmptyTextSink extends TextSink {}

interface HeadersProvider<P extends HeadersProvider<P>> { P setHeaders(String headers); }

interface Item<I extends Item<I>> extends HeadersProvider<I> {}

class RawItem implements Item {
    @Override public HeadersProvider setHeaders(String headers) { return this; }
}
//- /app/Bounds.java
package app;

/** 泛型方法的类型参数上界也相同才是同一个签名（JLS 8.4.4）。 */
class Configurer<O, B> {}

class DetailsConfigurer<O, B> extends Configurer<O, B> {}

class Builder<O, B> { public <C extends Configurer<O, B>> C apply(C configurer) { return configurer; } }

class ManagerBuilder extends Builder<String, Integer> {
    private <C extends DetailsConfigurer<String, Integer>> C apply(C configurer) { return configurer; }
}

class WrongBuilder extends Builder<String, Integer> {
    private <C extends Configurer<String, Integer>> C /*@visibility*/apply(C configurer) { return configurer; }
}
//? diag invalid-override narrower
//? diag name-clash clash
//? diag invalid-override raw_narrower
//? diag invalid-override visibility
//? diag missing-implementation unimplemented
//? diag exact
