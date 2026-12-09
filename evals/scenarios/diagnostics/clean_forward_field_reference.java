// 合法的字段引用：更早的字段、限定名、方法体和 lambda 体、嵌套类体和赋值左边。

interface ForwardGetter { int get(); }

class CleanForward {
    int earlier = 1;
    int a = earlier;
    int b = this.later;
    int get() { return later; }
    static int sa = CleanForward.sb;
    static int sb = 2;
    static int sc = 3;
    static int sd = sc;
    ForwardGetter lambda = () -> earlier;
    class Nested { int n = earlier; }
    int later = 4;
}

class CleanAssign {
    int x = (y = 1);
    int y;
}

class CleanBodies {
    int a = new Object() { int i = later; }.i;
    void f() { class Local { int i = later; } }
    int later = 1;
}
//? diag none
