//- /Base.java
class Base<T> {
    static class Item { void inherited() { } }
}
//- /Item.java
class Padding { int pad; }
class Item { }
//- /Use.java
class Use {
    // the declaration index of `Item` in its own file is the one of `Dummy` here
    void test() {
        new Base<>() {{
            class Dummy { }
            Item item = new Item();
            item.inherited();
        }};
    }
}
//? diag none
