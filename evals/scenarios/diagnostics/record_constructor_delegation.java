// issue #599：非规范构造器必须用 `this(...)` 委托给同一个记录的另一个构造器。
record A(int x) { /*@a*/A(String s) { } }
record B(int x) { /*@b*/B(String s) { super(); } }
record C(int x) { C(String s) { this(1); } }
record D(int x) { D(int x) { this.x = x; } }
record E(int x) { E { } }
class L {
    void m() {
        record F(int x) { /*@f*/F(String s) { } }
        record G(int x) { G(String s) { this(1); } }
    }
}
//? diag invalid-record-constructor a
//? diag invalid-record-constructor b
//? diag invalid-record-constructor f
//? diag exact
