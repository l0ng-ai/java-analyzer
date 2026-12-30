//? level 21
class FieldRead {
    final int fieldRead;
    FieldRead() { Object a = new Object() { int x = /*@field*/fieldRead; }; fieldRead = 1; }
}
class BlockRead {
    final int blockRead;
    BlockRead() { Object a = new Object() { { System.out.println(/*@block*/blockRead); } }; blockRead = 1; }
}
class StaticRead {
    static final int staticRead;
    static { Object a = new Object() { static int x = /*@static_read*/staticRead; }; staticRead = 1; }
}
class NestedRead {
    final int nestedRead;
    NestedRead() {
        Object a = new Object() { Object x = new Object() { int y = /*@nested*/nestedRead; }; };
        nestedRead = 1;
    }
}
class LambdaRead {
    final int lambdaRead;
    LambdaRead() {
        Object a = new Object() { Runnable r = () -> System.out.println(/*@lambda*/lambdaRead); };
        lambdaRead = 1;
    }
}
class Recovery {
    final int recovery;
    Recovery() {
        Object a = new Object() { int x = /*@first*/recovery; int y = recovery; };
        Object b = new Object() { int x = recovery; };
    }
}
class QualifiedRead {
    final int qualifiedRead;
    QualifiedRead() {
        Object a = new Object() { int x = QualifiedRead.this.qualifiedRead; int y = /*@qualified*/qualifiedRead; };
        qualifiedRead = 1;
    }
}
class InheritedRead {
    final int inheritedRead;
    InheritedRead() {
        Object a = new InheritedRead(1) { int x = this./*@inherited*/inheritedRead; };
        inheritedRead = 1;
    }
    InheritedRead(int i) { inheritedRead = i; }
}
class StaticThisRead {
    static final int staticThisRead;
    static { Object a = new StaticThisRead() { int x = this./*@static_this*/staticThisRead; }; staticThisRead = 1; }
}
class StaticOrder {
    static final int staticOrder;
    static { Object a = new Object() { int x = staticOrder; static int y = /*@static_order*/staticOrder; }; staticOrder = 1; }
}
//? diag uninitialized-variable field
//? diag uninitialized-variable block
//? diag uninitialized-variable static_read
//? diag uninitialized-variable nested
//? diag uninitialized-variable lambda
//? diag uninitialized-variable first
//? diag uninitialized-variable qualified
//? diag uninitialized-variable inherited
//? diag uninitialized-variable static_this
//? diag uninitialized-variable static_order
//? diag exact
