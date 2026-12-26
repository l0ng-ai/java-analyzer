// javac numbers a local or anonymous class with the first number that no declared class has:
// the first anonymous class of `Host` is `Host$2` here, not `Host$1`
class Host$1 {
    int size;
}

class Host$1Row {
    Host$1Row(String text) {}
}

class Host {
    Object anonymous = new Object() {
        int width;
        int twice() { return width * 2; }
    };

    int local() {
        record Row(int width) {}
        return new Row(1).width() + new Host$1().size;
    }

    Object declared = new Host$1Row("");
    Object wrong = new /*@noConstructor*/Host$1Row();

    static class Part {
        Object anonymous = new Object() {
            int width;
            int twice() { return width * 2; }
        };
    }

    static class Part$1 {
        int size;
    }

    int size = new Part$1().size;
}
//? diag argument-mismatch noConstructor
//? diag exact
