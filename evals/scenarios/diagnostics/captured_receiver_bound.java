//- /app/Base.java
package app;
class Base {
    static abstract class Builder<C extends Base, B extends Builder<C, B>> {
        B link;
        abstract B self();
        B id(int id) { return self(); }
        abstract C build();
    }
}
//- /app/Item.java
package app;
class Item extends Base {
    static abstract class ItemBuilder<C extends Item, B extends ItemBuilder<C, B>> extends Base.Builder<C, B> {
        B /*@size_decl*/size(int size) { return self(); }
    }
    static ItemBuilder<?, ?> builder() { return null; }
}
//- /app/Main.java
package app;
class Main {
    void take(Item item) {}
    void take(String text) {}
    static <C extends Item, B extends Item.ItemBuilder<C, B>> C finish(Item.ItemBuilder<C, B> builder) { return null; }
    void chain() {
        Item one = Item.builder().id(1).build();
        Item two = Item.builder().id(1).id(2)./*@size*/size(3).id(4).build();
        Item three = Item.builder().size(1).id(2).link.id(3).build();
        take(Item.builder().id(1).build());
    }
    void variable() {
        var step = Item.builder().id(1);
        take(step.size(2).build());
        take(step.id(2).build());
        take(finish(step.id(3)));
    }
    interface Sort<T, S extends Sort<T, S>> { S[] all(); }
    void lowerBound(Sort<? super String, ?> sort) {
        Sort<? super String, ?>[] all = sort.all();
    }
    static class Range<T extends Comparable<T>> {}
    static <T extends Comparable<T>, R extends Range<? extends T>> T lower(R range) { return null; }
    void ownBound(Range<?> range) {
        Comparable<?> lower = lower(range);
    }
}
//? def size -> size_decl
//? diag none
