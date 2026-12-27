class Main {
    static class Box { int value; }
    Box box;
    String field;
    int selector() { box = new Box(); return 0; }
    void unsafeReceiver() {
        /*@receiver*/switch (selector()) {
            case 0: box.value = 1; break;
            default: box.value = 2;
        }
    }
    void shadowed(Object obj) {
        /*@shadow*/switch (obj) {
            case String field: field = "local"; break;
            default: field = "field";
        }
    }
    void scoped(Object obj) {
        /*@scoped*/switch (obj) {
            case String target: target = "local"; break;
            default: throw new IllegalStateException();
        }
    }
    int safe(int n) {
        int result;
        /*@local*/switch(n) {
            case 0: result = 1; break;
            default: result = 2;
        }
        return result;
    }
    void safeField(int n) {
        /*@thisField*/switch(n) {
            case 0: this.field = "yes"; break;
            default: this.field = "no";
        }
    }
}
//? noassist switch_to_expression receiver
//? noassist switch_to_expression shadow
//? noassist switch_to_expression scoped
//? assist switch_to_expression local
//? assist switch_to_expression thisField
