class Outer {
    static class Cell<T> { }
    interface Take { void take(Cell<String> cell); }

    void overloads() {
        class Cell<T> { }
        class Both {
            void take(Cell<String> cell) { }
            void take(Outer.Cell<String> cell) { }
            void takeAll(Cell<String>[] cells) { }
            void takeAll(Outer.Cell<String>[] cells) { }
        }
        class Overload implements Take {
            public void take(Outer.Cell<String> cell) { }
            public void take(Cell<String> cell) { }
        }
        class Base { int size(Cell<String> cell) { return 1; } }
        class Sub extends Base { String size(Outer.Cell<String> cell) { return ""; } }
        @FunctionalInterface interface Single { void take(Cell<String> cell); }
        class /*@not_implemented*/Missing implements Take {
            public void take(Cell<String> cell) { }
        }
        class NoOverride implements Take {
            public void take(Outer.Cell<String> cell) { }
            @/*@no_override*/Override public void take(Cell<String> cell) { }
        }
    }
}
//? diag missing-implementation not_implemented
//? diag invalid-override no_override
//? diag exact
