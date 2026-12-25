class Outer {
    static String label() { return ""; }
    static int count(String s) { return 1; }

    static class Inner extends Hidden {
        String text() { return label().trim(); }
        int size() { return count("a"); }
        int viaSuper() { return super./*@super_private*/label(); }
    }

    static class Nested { private void own() { } }
    static class SubNested extends Nested {
        void call() {
            super.own();
            /*@nested_private*/own();
        }
    }

    Hidden anonymous() {
        return new Hidden() {
            String text() { return label().trim(); }
        };
    }
}

class Hidden {
    private int label() { return 1; }
    private void count(int n) { }
    int visible(int n) { return n; }
}

class Hides {
    static String visible() { return ""; }

    static class Inner extends Hidden {
        // an inherited method hides the outer one even when it is not applicable
        void call() { /*@inherited*/visible(); }
    }
}

class Defaults {
    interface Named { default int label() { return 1; } default int own() { return 1; } }
    interface Secret { private String own() { return ""; } }

    // the default methods are inherited, the private ones with the same signature are not
    static class Both extends Hidden implements Secret, Named {
        int sum() { return label() + own(); }
    }
}

class Recursive {
    private int depth() { return 1; }

    class Child extends Recursive {
        int below() { return depth(); }
    }
}
//? diag inaccessible-member super_private
//? diag unresolved-method nested_private
//? diag argument-mismatch inherited
//? diag exact
