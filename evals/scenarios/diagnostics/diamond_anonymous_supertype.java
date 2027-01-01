import java.util.AbstractMap;
import java.util.Comparator;
import java.util.concurrent.Callable;
import java.util.concurrent.Flow;
import java.util.function.Function;

class Main {
    interface Shape<T extends Number> { void draw(T value); }
    abstract static class Base<T> {
        T value;
        T get() { return value; }
        abstract void accept(T value);
    }

    static void subscribe(Flow.Subscriber<? super String> subscriber) {}

    void m(Comparator<? super CharSequence> parameter) {
        subscribe(new /*@missingClass*/Flow.Subscriber<>() {
            public void onSubscribe(Flow.Subscription s) {}
            public void /*@wrongParameter*/onNext(Integer item) {}
            void /*@weaker*/onError(Throwable t) {}
            public void /*@throws*/onComplete() throws Exception {}
        });
        Comparator<? super String> lower = new Comparator<>() {
            public int compare(String a, String b) { return a.length() - b.length(); }
        };
        Function<? super String, ? extends Number> both = new Function<>() {
            public Number apply(String s) { return s.length(); }
        };
        Shape<?> bound = new Shape<>() {
            public void draw(Number value) { value.intValue(); }
        };
        var none = new Callable<>() {
            public Object call() { return null; }
            int /*@ownMethod*/own() { return 1; }
        };
        none.own();
        Base<String> base = new Base<>() {
            void accept(String s) { this.value = get().trim(); super.get().trim(); int bad = /*@member*/get(); }
            private void helper() {}
            void /*@notOverriding*/extra() { helper(); }
        };
        base.value.trim();
        AbstractMap.SimpleEntry<String, Integer> entry = new AbstractMap.SimpleEntry<>("a", 1) {
            @Override public Integer getValue() { return super.getValue() + getKey().length(); }
            @/*@annotation*/Override public String value() { return ""; }
        };
        entry.getValue();
    }
}
//? diag missing-implementation missingClass
//? diag invalid-override wrongParameter
//? diag invalid-override weaker
//? diag invalid-override throws
//? diag invalid-override ownMethod
//? diag type-mismatch member
//? diag invalid-override notOverriding
//? diag invalid-override annotation
//? diag exact
