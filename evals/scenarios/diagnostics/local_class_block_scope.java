import java.util.List;

class Blocks {
    static class Shape { String name() { return ""; } }

    void sameName(boolean first, List<String> out) {
        if (first) {
            class Row { int size() { return 1; } Row self() { return this; } }
            int size = new Row().self().size();
        } else {
            class Row { String text(String[] parts) { return ""; } Row self() { return this; } }
            out.add(new Row().self().text(null).trim());
        }
        for (String s : out) { record Pair(String left) { } out.add(new Pair(s).left()); }
        for (String s : out) { record Pair(int left, String right) { } out.add(new Pair(1, s).right()); }
    }

    int cases(int kind) {
        return switch (kind) {
            case 1 -> { class Row { int size() { return 1; } } yield new Row().size(); }
            default -> { class Row { String text() { return ""; } } yield new Row().text().length(); }
        };
    }

    int groups(int kind) {
        switch (kind) {
            case 1: class Row { int size() { return 1; } } return new Row().size();
            default: class Column { Shape shape; } return new Column().shape.name().length();
        }
    }

    String afterBlock() {
        { class Shape { int size() { return 1; } } new Shape().size(); }
        return new Shape().name();
    }

    // the class in the body does not hide the one in the signature
    Shape signature(Shape shape) {
        class Shape { int size() { return 1; } }
        new Shape().size();
        return shape;
    }

    String useSignature() { return signature(new Shape()).name(); }

    void membersOfLocalClass() {
        class Node { int size() { return 1; } }
        {
            class User { Node node = new Node(); int size() { return node.size(); } }
            new User().size();
        }
        {
            class User { Node node = new Node(); String text() { return "" + node.size(); } }
            new User().text().trim();
        }
    }

    static class Box<T> { }
    static class Parent { static class Item { } }

    // types the scope does not know, with the name of a local class of a finished block
    void recordHeader() {
        { class Item { } }
        record Order(Item item) { record Item(int id) { } }
        { class Item { } }
    }

    void diamondBody() {
        { class T { } class Item { } }
        new Box<>() {
            class Item { }
            Item item;
            private <T> T same(T value) { return value; }
            private void nested() { class Item { int size; } int size = new Item().size; }
        };
        { class T { } class Item { } }
    }

    void classInDiamondBody() {
        { class Item { } }
        new Box<>() {
            class Holder { class Item { } Item item; }
            class Block { void own() { class Item { } Item item = new Item(); } }
            class Child extends Parent { Item item; }
        };
        { class Item { } }
    }

    void localClassBody() {
        { class Item { } }
        class Holder { void own() { record Order(Item item) { record Item(int id) { } } } }
        { class Item { } }
    }

    void finishedInOtherMethod() { record Order(Item item) { record Item(int id) { } } }

    void missing() {
        { class Row { int size() { return 1; } } }
        { class Row { String text() { return ""; } } new Row()./*@wrong_member*/size(); }
    }
}
//? diag unresolved-method wrong_member
//? diag exact
