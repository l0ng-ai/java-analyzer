class Box<T> {}
class Parent {
    void accept(Box<String> box) {}
}
class Child extends Parent {
    @Override void /*@raw*/accept(Box box) {}
    void /*@other*/accept(int n) {}
    void run(Box<String> value) {
        /*@one*/accept(value);
        /*@two*/accept(1);
    }
}
//? def one -> raw
//? def two -> other
//? diag none
