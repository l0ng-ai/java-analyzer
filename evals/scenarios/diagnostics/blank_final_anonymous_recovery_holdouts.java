//? level 21
class NestedMissing {
    final int f;
    NestedMissing() {
        Object a = new Object() { Object b = new Object() { int x = /*@nested*/f; }; };
    }
}
class BothBranches {
    final int f;
    BothBranches(boolean b) {
        Object a = new Object() {
            {
                if (b) System.out.println(/*@then*/f);
                else System.out.println(/*@else*/f);
            }
        };
    }
}
class ReadOrThrow {
    final int f;
    ReadOrThrow(boolean b) {
        Object a = new Object() {
            { if (b) System.out.println(/*@normal*/f); else throw new RuntimeException(); }
        };
    }
}
class UnrelatedWrite {
    final int f;
    UnrelatedWrite() {
        Object a = new Object() { int x = /*@unrelated*/f; int y; { y = 1; } };
    }
}
class StaticInheritedReceiver {
    final int f;
    StaticInheritedReceiver() {
        Object a = new Object() {
            static Object b = new StaticInheritedReceiver(1) { int x = this./*@inherited*/f; };
        };
        f = 1;
    }
    StaticInheritedReceiver(int n) { f = n; }
}
//? diag uninitialized-variable nested
//? diag uninitialized-variable then
//? diag uninitialized-variable else
//? diag uninitialized-variable normal
//? diag uninitialized-variable unrelated
//? diag uninitialized-variable inherited
//? diag exact
